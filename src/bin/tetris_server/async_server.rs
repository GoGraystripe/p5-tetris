use super::benchmark::{MATCH_INTERVAL, Ticket, match_metrics, take_matches};
use super::{
    Args, MAX_LINE_BYTES, MatchGame, OUTBOX_CAPACITY, Phase, Ratings, ResultForPlayer,
    TICK_INTERVAL, leaderboard_response, outcome_if_finished, parse_input, record_result,
    register_name, valid_username,
};
use std::collections::{HashSet, VecDeque};
use std::io;
use std::net::TcpListener as StdListener;
use std::sync::{Arc, Mutex};
use std::time::Instant as SampleInstant;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, tcp::OwnedReadHalf};
use tokio::runtime::Builder;
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use tokio::task;
use tokio::time::{self, Instant, MissedTickBehavior};

struct Peer {
    outgoing: mpsc::Sender<Arc<str>>,
    closed: watch::Sender<bool>,
    phase: Mutex<Phase>,
}

impl Peer {
    fn send(&self, message: impl Into<Arc<str>>) -> bool {
        if self.is_closed() {
            return false;
        }

        // close a slow connection instead of waiting for space in its queue
        if self.outgoing.try_send(message.into()).is_err() {
            self.close();
            return false;
        }

        true
    }

    fn close(&self) {
        self.closed.send_replace(true);
    }

    fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    fn handle_game_input(&self, line: Option<&str>) -> bool {
        let mut phase = self.phase.lock().unwrap();
        let Phase::Playing(slot) = &mut *phase else {
            return false;
        };

        // keep the first valid input until the next tick takes it
        if slot.is_none() {
            *slot = line.and_then(parse_input);
        }

        true
    }
}

struct Player {
    username: String,
    peer: Arc<Peer>,
    ticket: Ticket,
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Player>,
    busy: HashSet<String>,
}

struct Server {
    args: Args,
    ratings: Arc<AsyncMutex<Ratings>>,
    queue: Mutex<Queue>,
}

pub(super) fn run(args: Args, listener: StdListener, ratings: Ratings) -> io::Result<()> {
    listener.set_nonblocking(true)?;
    let runtime = Builder::new_multi_thread().enable_all().build()?;

    runtime.block_on(async move {
        let listener = TcpListener::from_std(listener)?;
        eprintln!("listening on {}", listener.local_addr()?);

        let server = Arc::new(Server {
            args,
            ratings: Arc::new(AsyncMutex::new(ratings)),
            queue: Mutex::new(Queue::default()),
        });

        let matchmaker = Arc::clone(&server);
        tokio::spawn(async move {
            let mut clock = time::interval(MATCH_INTERVAL);
            clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                clock.tick().await;
                matchmaker.start_matches();
            }
        });

        loop {
            let (socket, _) = match listener.accept().await {
                Ok(connection) => connection,
                Err(error) => {
                    eprintln!("could not accept connection: {error}");
                    time::sleep(std::time::Duration::from_millis(50)).await;
                    continue;
                }
            };

            let server = Arc::clone(&server);
            tokio::spawn(async move {
                if let Err(error) = serve_connection(server, socket).await {
                    eprintln!("connection ended: {error}");
                }
            });
        }
    })
}

async fn serve_connection(server: Arc<Server>, socket: TcpStream) -> io::Result<()> {
    socket.set_nodelay(true)?;
    let (reader, mut writer) = socket.into_split();
    let (outgoing, mut messages) = mpsc::channel::<Arc<str>>(OUTBOX_CAPACITY);
    let (closed, mut close_signal) = watch::channel(false);

    let peer = Arc::new(Peer {
        outgoing,
        closed,
        phase: Mutex::new(Phase::Idle),
    });

    let write_messages = async {
        while let Some(message) = messages.recv().await {
            writer.write_all(message.as_bytes()).await?;
        }
        Ok(())
    };

    // close the connection when reading or writing stops
    let result = tokio::select! {
        result = read_commands(&server, &peer, reader) => result,
        result = write_messages => result,
        _ = close_signal.changed() => Ok(()),
    };

    peer.close();
    server.remove_waiting_peer(&peer);
    result
}

async fn read_commands(
    server: &Arc<Server>,
    peer: &Arc<Peer>,
    reader: OwnedReadHalf,
) -> io::Result<()> {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    let mut discarding = false;

    loop {
        line.clear();
        let count = (&mut reader)
            .take(MAX_LINE_BYTES + 1)
            .read_until(b'\n', &mut line)
            .await?;

        if count == 0 {
            return Ok(());
        }

        // skip the rest of a long line and report it once
        if line.last() != Some(&b'\n') {
            discarding = true;
            continue;
        }

        let valid = !discarding && count as u64 <= MAX_LINE_BYTES && line.is_ascii();
        discarding = false;

        let command = if valid {
            line.pop();
            std::str::from_utf8(&line).ok()
        } else {
            None
        };

        server.handle_command(peer, command).await?;
    }
}

impl Server {
    async fn handle_command(
        self: &Arc<Self>,
        peer: &Arc<Peer>,
        line: Option<&str>,
    ) -> io::Result<()> {
        if peer.handle_game_input(line) {
            return Ok(());
        }

        if line == Some("LEADERBOARD") {
            let ratings = self.ratings.lock().await.clone();
            let response = task::spawn_blocking(move || leaderboard_response(&ratings))
                .await
                .map_err(io::Error::other)?;
            peer.send(response);
            return Ok(());
        }

        match line.and_then(|line| line.split_once(' ')) {
            Some(("REGISTER", username)) if valid_username(username) => {
                let username = username.to_owned();
                let mut ratings = Arc::clone(&self.ratings).lock_owned().await;

                // keep the lock until the save finishes even if the client leaves
                let reply = task::spawn_blocking(move || register_name(&mut ratings, &username))
                    .await
                    .map_err(io::Error::other)?;

                peer.send(reply);
            }
            Some(("MATCHMAKE", username)) if valid_username(username) => {
                let elo = self.ratings.lock().await.get(username).map(|rating| rating.elo);
                if let Some(elo) = elo {
                    self.enqueue(peer, username, elo);
                } else {
                    peer.send("ERR\n");
                }
            }
            _ => {
                peer.send("ERR\n");
            }
        }

        Ok(())
    }

    fn enqueue(&self, peer: &Arc<Peer>, username: &str, elo: f64) {
        let mut queue = self.queue.lock().unwrap();

        if queue.busy.contains(username) || !matches!(*peer.phase.lock().unwrap(), Phase::Idle) {
            peer.send("ERR\n");
            return;
        }

        if !peer.send("QUEUEING\n") {
            return;
        }

        let player = Player {
            username: username.to_owned(),
            peer: Arc::clone(peer),
            ticket: Ticket::new(elo),
        };
        queue.busy.insert(player.username.clone());
        *peer.phase.lock().unwrap() = Phase::Queued;
        queue.waiting.push_back(player);
    }

    fn remove_waiting_peer(&self, peer: &Arc<Peer>) {
        let mut queue = self.queue.lock().unwrap();

        if let Some(index) = queue
            .waiting
            .iter()
            .position(|player| Arc::ptr_eq(&player.peer, peer))
        {
            let player = queue.waiting.remove(index).unwrap();
            queue.busy.remove(&player.username);
        }
    }

    fn start_matches(self: &Arc<Self>) {
        let (now, pairs) = {
            let mut queue = self.queue.lock().unwrap();
            let Queue { waiting, busy, .. } = &mut *queue;
            waiting.retain(|player| {
                if player.peer.is_closed() {
                    busy.remove(&player.username);
                    false
                } else {
                    true
                }
            });

            let now = SampleInstant::now();
            let pairs = take_matches(waiting, |player| player.ticket, now);
            for player in pairs.iter().flatten() {
                *player.peer.phase.lock().unwrap() = Phase::Playing(None);
            }
            (now, pairs)
        };

        for players in pairs {
            let metrics = match_metrics(players[0].ticket, players[1].ticket, now);
            let server = Arc::clone(self);
            tokio::spawn(async move {
                server.run_game(players, metrics).await;
            });
        }
    }

    async fn run_game(&self, players: [Player; 2], metrics: String) {
        let resources = self.args.resources.clone();

        let mut game = match task::spawn_blocking(move || MatchGame::new(&resources)).await {
            Ok(game) => game,
            Err(error) => {
                eprintln!("could not start game: {error}");
                self.release_players(&players, None);
                return;
            }
        };

        for (id, player) in players.iter().enumerate() {
            player
                .peer
                .send(format!("GAME_START {id} {}\n", game.seed));
        }

        let mut clock = time::interval_at(Instant::now() + TICK_INTERVAL, TICK_INTERVAL);

        // skip missed ticks instead of running them all at once
        clock.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut results = [ResultForPlayer::Draw; 2];

        for tick in 0..self.args.max_game_ticks {
            clock.tick().await;
            let woke_at = SampleInstant::now();

            if let Some(outcome) = disconnected_outcome(&players) {
                results = outcome;
                break;
            }

            let (frame, outcome) = game.step(tick, woke_at, take_actions(&players));
            let frame: Arc<str> = frame.into();

            players[0].peer.send(Arc::clone(&frame));
            players[1].peer.send(frame);

            if let Some(outcome) = outcome.or_else(|| disconnected_outcome(&players)) {
                results = outcome;
                break;
            }
        }

        let trace_dir = self.args.trace_dir.clone();
        let stats_dir = self.args.tick_stats.clone();
        if let Err(error) = task::spawn_blocking(move || {
            game.save_outputs(&trace_dir, stats_dir.as_deref(), &metrics);
        })
        .await
        {
            eprintln!("could not finish game output: {error}");
        }

        let names = players.each_ref().map(|player| player.username.clone());
        let mut ratings = Arc::clone(&self.ratings).lock_owned().await;

        let saved = task::spawn_blocking(move || {
            record_result(&mut ratings, [&names[0], &names[1]], results);
        })
        .await;

        if let Err(error) = saved {
            eprintln!("could not finish game result: {error}");
            self.release_players(&players, None);
        } else {
            self.release_players(&players, Some(results));
        }
    }

    fn release_players(&self, players: &[Player; 2], results: Option<[ResultForPlayer; 2]>) {
        let mut queue = self.queue.lock().unwrap();

        for (id, player) in players.iter().enumerate() {
            let mut phase = player.peer.phase.lock().unwrap();
            if let Some(results) = results {
                player.peer.send(results[id].message());
            } else {
                player.peer.close();
            }
            *phase = Phase::Idle;
            queue.busy.remove(&player.username);
        }
    }
}

fn take_actions(players: &[Player; 2]) -> [char; 2] {

    let mut zero = players[0].peer.phase.lock().unwrap();
    let mut one = players[1].peer.phase.lock().unwrap();

    [&mut *zero, &mut *one].map(|phase| match phase {
        Phase::Playing(slot) => slot.take().unwrap_or('E'),
        _ => 'E',
    })
}

fn disconnected_outcome(players: &[Player; 2]) -> Option<[ResultForPlayer; 2]> {
    outcome_if_finished(players[0].peer.is_closed(), players[1].peer.is_closed())
}
