use clap::{Parser, ValueEnum};
use p5_tetris::game::Game;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[path = "tetris_server/process.rs"]
mod process;

#[path = "tetris_server/async_server.rs"]
mod async_server;

#[path = "tetris_server/benchmark.rs"]
mod benchmark;

use benchmark::{MATCH_INTERVAL, Ticket, match_metrics, take_matches, write_tick_stats};

const TICK_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 60);
const MAX_LINE_BYTES: u64 = 1024;
const OUTBOX_CAPACITY: usize = 256;
const LEADERBOARD_FILE: &str = "leaderboard.json";

#[derive(Parser)]
struct Args {
    #[arg(long)]
    resources: PathBuf,

    #[arg(long)]
    port: u16,

    #[arg(long)]
    mode: Mode,

    #[arg(long)]
    trace_dir: PathBuf,

    #[arg(long, default_value_t = 18_000)]
    max_game_ticks: u32,

    #[arg(long, hide = true)]
    game_child: bool,

    #[arg(long)]
    tick_stats: Option<PathBuf>,

    #[arg(long, hide = true, allow_hyphen_values = true)]
    match_metrics: Option<String>,
}

#[derive(Clone, ValueEnum)]
enum Mode {
    Threads,
    MultiProcess,
    Async,
}

#[derive(Clone, Serialize, Deserialize)]
struct Rating {
    elo: f64,
    wins: u64,
    losses: u64,
    draws: u64,
}

impl Default for Rating {
    fn default() -> Self {
        Self {
            elo: 1000.0,
            wins: 0,
            losses: 0,
            draws: 0,
        }
    }
}

type Ratings = BTreeMap<String, Rating>;

#[derive(Clone, Copy)]
enum ResultForPlayer {
    Win,
    Loss,
    Draw,
}

impl ResultForPlayer {
    fn message(self) -> &'static str {
        match self {
            Self::Win => "GAMEOVER WIN\n",
            Self::Loss => "GAMEOVER LOSS\n",
            Self::Draw => "GAMEOVER DRAW\n",
        }
    }

    fn apply(self, rating: &mut Rating, opponent_elo: f64) {
        let score = match self {
            Self::Win => {
                rating.wins += 1;
                1.0
            }
            Self::Loss => {
                rating.losses += 1;
                0.0
            }
            Self::Draw => {
                rating.draws += 1;
                0.5
            }
        };

        let expected = 1.0 / (1.0 + 10_f64.powf((opponent_elo - rating.elo) / 400.0));
        rating.elo += 32.0 * (score - expected);
    }
}

enum Phase {
    Idle,
    Queued,
    Playing(Option<char>),
}

struct Peer {
    socket: Arc<TcpStream>,
    outbox: SyncSender<Arc<str>>,
    phase: Mutex<Phase>,
    disconnected: AtomicBool,
}

impl Peer {
    fn send(&self, message: impl Into<Arc<str>>) -> bool {
        if self.is_disconnected() {
            return false;
        }

        // disconnect a slow reader before its output can stall the game
        if self.outbox.try_send(message.into()).is_err() {
            self.close();
            return false;
        }

        true
    }

    fn close(&self) {
        self.disconnected.store(true, Ordering::Relaxed);
        let _ = self.socket.shutdown(Shutdown::Both);
    }

    fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::Relaxed)
    }
}

struct Player {
    username: String,
    peer: Arc<Peer>,
    ticket: Ticket,
}

struct Lobby {
    ratings: Ratings,
    waiting: VecDeque<Player>,
    busy: HashSet<String>,
}

struct Server {
    args: Args,
    lobby: Mutex<Lobby>,
}

impl Server {
    fn handle_line(self: &Arc<Self>, peer: &Arc<Peer>, line: Option<&str>) {
        let mut phase = peer.phase.lock().unwrap();

        if let Phase::Playing(slot) = &mut *phase {
            // keep the first valid input until the next tick takes it
            if slot.is_none() {
                *slot = line.and_then(parse_input);
            }
            return;
        }

        drop(phase);

        match line {
            Some("LEADERBOARD") => self.send_leaderboard(peer),
            Some(line) => match line.split_once(' ') {
                Some(("REGISTER", username)) if valid_username(username) => {
                    self.register(peer, username);
                }
                Some(("MATCHMAKE", username)) if valid_username(username) => {
                    self.matchmake(peer, username);
                }
                _ => {
                    peer.send("ERR\n");
                }
            },
            None => {
                peer.send("ERR\n");
            }
        }
    }

    fn register(&self, peer: &Peer, username: &str) {
        let mut lobby = self.lobby.lock().unwrap();
        peer.send(register_name(&mut lobby.ratings, username));
    }

    fn send_leaderboard(&self, peer: &Peer) {
        let ratings = self.lobby.lock().unwrap().ratings.clone();
        peer.send(leaderboard_response(&ratings));
    }

    fn matchmake(self: &Arc<Self>, peer: &Arc<Peer>, username: &str) {
        let mut lobby = self.lobby.lock().unwrap();

        if !lobby.ratings.contains_key(username)
            || lobby.busy.contains(username)
            || !matches!(*peer.phase.lock().unwrap(), Phase::Idle)
        {
            peer.send("ERR\n");
            return;
        }
        if !peer.send("QUEUING\n") {
            return;
        }

        let player = Player {
            username: username.to_owned(),
            peer: Arc::clone(peer),
            ticket: Ticket::new(lobby.ratings[username].elo),
        };
        lobby.busy.insert(player.username.clone());
        *peer.phase.lock().unwrap() = Phase::Queued;
        lobby.waiting.push_back(player);
    }

    fn remove_waiting_peer(&self, peer: &Arc<Peer>) {
        let mut lobby = self.lobby.lock().unwrap();

        if let Some(index) = lobby
            .waiting
            .iter()
            .position(|player| Arc::ptr_eq(&player.peer, peer))
        {
            let player = lobby.waiting.remove(index).unwrap();
            lobby.busy.remove(&player.username);
        }
    }

    fn start_matches(self: &Arc<Self>) {
        let (now, pairs) = {
            let mut lobby = self.lobby.lock().unwrap();
            let Lobby { waiting, busy, .. } = &mut *lobby;
            waiting.retain(|player| {
                if player.peer.is_disconnected() {
                    busy.remove(&player.username);
                    false
                } else {
                    true
                }
            });

            let now = Instant::now();
            let pairs = take_matches(waiting, |player| player.ticket, now);
            for player in pairs.iter().flatten() {
                *player.peer.phase.lock().unwrap() = Phase::Playing(None);
            }
            (now, pairs)
        };

        for players in pairs {
            let metrics = match_metrics(players[0].ticket, players[1].ticket, now);
            let server = Arc::clone(self);
            thread::spawn(move || server.run_game(players, metrics));
        }
    }

    fn run_game(&self, players: [Player; 2], metrics: String) {
        let mut game = MatchGame::new(&self.args.resources);
        let seed = game.seed;

        for (id, player) in players.iter().enumerate() {
            player.peer.send(format!("GAME_START {id} {seed}\n"));
        }

        let mut deadline = Instant::now();
        let mut results = [ResultForPlayer::Draw; 2];

        for tick in 0..self.args.max_game_ticks {
            // use a fixed schedule so processing time does not shift future ticks
            deadline += TICK_INTERVAL;
            thread::sleep(deadline.saturating_duration_since(Instant::now()));
            let woke_at = Instant::now();

            if let Some(outcome) = outcome_if_finished(
                players[0].peer.is_disconnected(),
                players[1].peer.is_disconnected(),
            ) {
                results = outcome;
                break;
            }

            let (frame, outcome) = game.step(tick, woke_at, take_actions(&players));

            let frame: Arc<str> = frame.into();

            players[0].peer.send(Arc::clone(&frame));
            players[1].peer.send(frame);

            if let Some(outcome) = outcome {
                results = outcome;
                break;
            }

            if let Some(outcome) = outcome_if_finished(
                players[0].peer.is_disconnected(),
                players[1].peer.is_disconnected(),
            ) {
                results = outcome;
                break;
            }
        }

        game.save_outputs(
            &self.args.trace_dir,
            self.args.tick_stats.as_deref(),
            &metrics,
        );

        self.finish_game(&players, results);
    }

    fn finish_game(&self, players: &[Player; 2], results: [ResultForPlayer; 2]) {
        let mut lobby = self.lobby.lock().unwrap();

        record_result(
            &mut lobby.ratings,
            [&players[0].username, &players[1].username],
            results,
        );

        for (player, result) in players.iter().zip(results) {
            let mut phase = player.peer.phase.lock().unwrap();
            player.peer.send(result.message());
            *phase = Phase::Idle;
            lobby.busy.remove(&player.username);
        }
    }
}

fn handle_connection(server: Arc<Server>, socket: TcpStream) -> io::Result<()> {
    socket.set_nodelay(true)?;

    let socket = Arc::new(socket);
    let (outbox, outgoing) = mpsc::sync_channel::<Arc<str>>(OUTBOX_CAPACITY);

    let writer_socket = Arc::clone(&socket);
    thread::spawn(move || {
        let mut writer = writer_socket.as_ref();
        for message in outgoing {
            if writer.write_all(message.as_bytes()).is_err() {
                let _ = writer.shutdown(Shutdown::Both);
                break;
            }
        }
    });

    let peer = Arc::new(Peer {
        socket: Arc::clone(&socket),
        outbox,
        phase: Mutex::new(Phase::Idle),
        disconnected: AtomicBool::new(false),
    });

    let result = read_commands(&server, &peer, socket.as_ref());
    peer.close();
    server.remove_waiting_peer(&peer);
    result
}

fn read_commands(server: &Arc<Server>, peer: &Arc<Peer>, socket: &TcpStream) -> io::Result<()> {
    let mut reader = BufReader::new(socket);
    let mut line = Vec::new();

    loop {
        line.clear();
        if (&mut reader)
            .take(MAX_LINE_BYTES + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }

        // consume the rest of a malformed line without growing the buffer
        let complete = line.last() == Some(&b'\n');
        if !complete {
            reader.skip_until(b'\n')?;
        }

        if complete && line.len() <= MAX_LINE_BYTES as usize && line.is_ascii() {
            line.pop();
            server.handle_line(peer, std::str::from_utf8(&line).ok());
        } else {
            server.handle_line(peer, None);
        }
    }
}

fn valid_username(username: &str) -> bool {
    username.len() <= 32
        && username.is_ascii()
        && !username.trim().is_empty()
        && !username.contains(['\r', '\n'])
}

fn parse_input(line: &str) -> Option<char> {
    match line.strip_prefix("INPUT ")?.as_bytes() {
        [action @ (b'C' | b'W' | b'L' | b'R' | b'D' | b'H' | b'E')] => Some(char::from(*action)),
        _ => None,
    }
}

fn take_actions(players: &[Player; 2]) -> [char; 2] {
    let mut zero = players[0].peer.phase.lock().unwrap();
    let mut one = players[1].peer.phase.lock().unwrap();

    fn take(phase: &mut Phase) -> char {
        match phase {
            Phase::Playing(slot) => slot.take().unwrap_or('E'),
            _ => 'E',
        }
    }

    [take(&mut zero), take(&mut one)]
}

fn outcome_if_finished(p0_lost: bool, p1_lost: bool) -> Option<[ResultForPlayer; 2]> {
    use ResultForPlayer::{Draw, Loss, Win};

    match (p0_lost, p1_lost) {
        (true, true) => Some([Draw, Draw]),
        (true, false) => Some([Loss, Win]),
        (false, true) => Some([Win, Loss]),
        (false, false) => None,
    }
}

fn load_ratings() -> io::Result<Ratings> {
    match fs::read(LEADERBOARD_FILE) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Ratings::new()),
        Err(error) => Err(error),
    }
}

fn save_ratings(ratings: &Ratings) -> io::Result<()> {
    let path = Path::new(LEADERBOARD_FILE);
    let temp = path.with_extension("tmp");
    let bytes = serde_json::to_vec(ratings).map_err(io::Error::other)?;

    // replace the saved leaderboard only after writing the whole snapshot
    fs::write(&temp, bytes)?;
    fs::rename(temp, path)
}

fn write_trace(dir: &Path, seed: u64, traces: &[String; 2]) -> io::Result<String> {
    for suffix in 0_u64.. {
        let filename = format!("{seed}-{suffix}.txt");
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(&filename))
        {
            Ok(mut file) => {
                // same as the project 5 multiplayer format: player 0 then player 1
                write!(file, "{}\n{}\n", traces[0], traces[1])?;
                return Ok(filename);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }

    Err(io::Error::other("no available trace filename"))
}

struct MatchGame {
    seed: u64,
    zero: Game,
    one: Game,
    traces: [String; 2],
    timestamps: Vec<Instant>,
}

impl MatchGame {
    fn new(resources: &Path) -> Self {
        let seed = rand::random::<u64>();
        Self {
            seed,
            // the GAME_START seed is only for the bots, pieces use config.json
            // so the traces replay the same way as project 5
            zero: Game::load(resources),
            one: Game::load(resources),
            traces: [String::new(), String::new()],
            timestamps: Vec::new(),
        }
    }

    fn step(
        &mut self,
        tick: u32,
        woke_at: Instant,
        [p0, p1]: [char; 2],
    ) -> (String, Option<[ResultForPlayer; 2]>) {

        // record only ticks that apply actions
        self.timestamps.push(woke_at);

        Game::multiplayer_tick(&mut self.zero, &mut self.one, p0, p1);

        self.traces[0].push(p0);
        self.traces[1].push(p1);

        let frame = format!("FRAME {tick} {p0} {p1}\n");
        let outcome = outcome_if_finished(self.zero.game_over, self.one.game_over);
        (frame, outcome)
    }

    fn save_outputs(&self, trace_dir: &Path, stats_dir: Option<&Path>, metrics: &str) {
        let result = (|| -> io::Result<()> {
            let filename = write_trace(trace_dir, self.seed, &self.traces)?;
            if let Some(dir) = stats_dir {
                let file = fs::File::create(dir.join(&filename))?;
                let mut output = io::BufWriter::new(file);
                write_tick_stats(&mut output, &self.timestamps)?;
                output.flush()?;
                fs::write(dir.join("matches").join(filename), format!("{metrics}\n"))?;
            }
            Ok(())
        })();

        if let Err(error) = result {
            eprintln!("could not save game output: {error}");
        }
    }
}

fn leaderboard_response(ratings: &Ratings) -> String {
    let mut rows: Vec<_> = ratings.iter().collect();
    rows.sort_by(|(name_a, a), (name_b, b)| {
        b.elo.total_cmp(&a.elo).then_with(|| name_a.cmp(name_b))
    });

    let mut response = format!("LEADERBOARD {}\n", rows.len());
    for (index, (username, rating)) in rows.into_iter().enumerate() {
        writeln!(
            response,
            "{} {} {:.3} {} {} {}",
            index + 1,
            username,
            rating.elo,
            rating.wins,
            rating.losses,
            rating.draws
        )
        .unwrap();
    }

    response
}

fn record_result(ratings: &mut Ratings, names: [&str; 2], results: [ResultForPlayer; 2]) {
    let old_elo = [ratings[names[0]].elo, ratings[names[1]].elo];

    for id in 0..2 {
        let rating = ratings.get_mut(names[id]).unwrap();
        results[id].apply(rating, old_elo[1 - id]);
    }

    if let Err(error) = save_ratings(ratings) {
        eprintln!("could not save game result: {error}");
    }
}

fn register_name(ratings: &mut Ratings, username: &str) -> &'static str {
    if ratings.contains_key(username) {
        return "ERR\n";
    }

    ratings.insert(username.to_owned(), Rating::default());
    if let Err(error) = save_ratings(ratings) {
        ratings.remove(username);
        eprintln!("could not save registration: {error}");
        return "ERR\n";
    }

    "OK\n"
}

fn main() -> io::Result<()> {
    let args = Args::parse();
    if args.max_game_ticks == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--max-game-ticks must be at least 1",
        ));
    }

    if args.game_child {
        std::process::exit(process::run_child(&args));
    }

    // check the game resources before accepting any connections
    Game::load(&args.resources);
    fs::create_dir_all(&args.trace_dir)?;
    if let Some(dir) = &args.tick_stats {
        fs::create_dir_all(dir.join("matches"))?;
        if dir.canonicalize()? == args.trace_dir.canonicalize()? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--tick-stats and --trace-dir must be different directories",
            ));
        }
    }

    let ratings = load_ratings()?;

    let listener = TcpListener::bind(("0.0.0.0", args.port))?;

    if matches!(args.mode, Mode::MultiProcess) {
        return process::run_parent(args, listener, ratings);
    }

    if matches!(args.mode, Mode::Async) {
        return async_server::run(args, listener, ratings);
    }

    let server = Arc::new(Server {
        args,
        lobby: Mutex::new(Lobby {
            ratings,
            waiting: VecDeque::new(),
            busy: HashSet::new(),
        }),
    });

    eprintln!("listening on {}", listener.local_addr()?);

    let matchmaker = Arc::clone(&server);
    thread::spawn(move || loop {
        thread::sleep(MATCH_INTERVAL);
        matchmaker.start_matches();
    });

    for incoming in listener.incoming() {
        match incoming {
            Ok(socket) => {
                let server = Arc::clone(&server);
                thread::spawn(move || {
                    if let Err(error) = handle_connection(server, socket) {
                        eprintln!("connection ended: {error}");
                    }
                });
            }
            Err(error) => eprintln!("could not accept connection: {error}"),
        }
    }

    Ok(())
}
