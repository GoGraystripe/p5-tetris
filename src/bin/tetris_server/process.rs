use super::benchmark::{MATCH_INTERVAL, Ticket, match_metrics, plan_matches};
use super::{
    Args, MAX_LINE_BYTES, MatchGame, OUTBOX_CAPACITY, Ratings, ResultForPlayer, TICK_INTERVAL,
    leaderboard_response, outcome_if_finished, parse_input, record_result, register_name,
    valid_username,
};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ResultForPlayer::{Draw, Loss, Win};

const P0_WINS: i32 = 10;
const P1_WINS: i32 = 11;
const DRAW: i32 = 12;

enum Incoming {
    Pending,
    Malformed,
    Line(String),
}

struct Connection {
    stream: TcpStream,
    username: Option<String>,
    ticket: Option<Ticket>,
    input: Vec<u8>,
    discarding: bool,
    output: VecDeque<String>,
    written: usize,
}

impl Connection {
    fn new(stream: TcpStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        stream.set_nodelay(true)?;
        Ok(Self {
            stream,
            username: None,
            ticket: None,
            input: Vec::new(),
            discarding: false,
            output: VecDeque::new(),
            written: 0,
        })
    }

    fn poll_fd(&self, read: bool) -> libc::pollfd {
        let mut events = if read { libc::POLLIN } else { 0 };
        if !self.output.is_empty() {
            events |= libc::POLLOUT;
        }
        poll_fd(self.stream.as_raw_fd(), events)
    }

    fn send(&mut self, message: impl Into<String>) -> io::Result<()> {
        if self.output.len() >= OUTBOX_CAPACITY {
            return Err(io::Error::other("client output queue is full"));
        }

        self.output.push_back(message.into());
        self.flush()
    }

    fn flush(&mut self) -> io::Result<()> {
        while let Some(message) = self.output.front() {
            match self.stream.write(&message.as_bytes()[self.written..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => {
                    self.written += count;
                    if self.written == message.len() {
                        self.output.pop_front();
                        self.written = 0;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }

        Ok(())
    }

    fn receive(&mut self) -> io::Result<Incoming> {
        let mut bytes = [0; MAX_LINE_BYTES as usize + 1];

        // leave bytes after the newline in the socket for the next reader
        let available = match self.stream.peek(&mut bytes) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Ok(Incoming::Pending);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                return Ok(Incoming::Pending);
            }
            Err(error) => return Err(error),
        };

        let newline = bytes[..available].iter().position(|&byte| byte == b'\n');
        let count = newline.map_or(available, |index| index + 1);
        self.stream.read_exact(&mut bytes[..count])?;

        if self.input.len() + count > MAX_LINE_BYTES as usize || !bytes[..count].is_ascii() {
            self.discarding = true;
            self.input.clear();
        }

        if self.discarding {
            if newline.is_some() {
                self.discarding = false;
                return Ok(Incoming::Malformed);
            }
            return Ok(Incoming::Pending);
        }

        self.input.extend_from_slice(&bytes[..count]);
        if newline.is_none() {
            return Ok(Incoming::Pending);
        }

        self.input.pop();
        let line = String::from_utf8(std::mem::take(&mut self.input)).unwrap();
        Ok(Incoming::Line(line))
    }

    fn ready_for_game(&self) -> bool {
        self.output.is_empty() && self.input.is_empty() && !self.discarding
    }

    fn close(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

fn poll_fd(fd: RawFd, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd,
        events,
        revents: 0,
    }
}

fn wait_for_io(fds: &mut [libc::pollfd], timeout: Option<Duration>) -> io::Result<()> {
    let milliseconds = match timeout {
        Some(time) if time.is_zero() => 0,
        Some(time) => (time.as_nanos().div_ceil(1_000_000)).min(i32::MAX as u128) as i32,
        None => -1,
    };

    // poll reads and updates only the descriptors in this slice
    let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, milliseconds) };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }

    Ok(())
}

fn readable(events: libc::c_short) -> bool {
    events & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
}

struct ActiveGame {
    child: Child,
    players: [Connection; 2],
}

struct Parent {
    args: Args,
    executable: std::path::PathBuf,
    listener: TcpListener,
    ratings: Ratings,
    connections: BTreeMap<RawFd, Connection>,
    waiting: VecDeque<RawFd>,
    busy: HashSet<String>,
    games: Vec<ActiveGame>,
}

pub(super) fn run_parent(args: Args, listener: TcpListener, ratings: Ratings) -> io::Result<()> {
    listener.set_nonblocking(true)?;
    eprintln!("listening on {}", listener.local_addr()?);

    Parent {
        args,
        executable: std::env::current_exe()?,
        listener,
        ratings,
        connections: BTreeMap::new(),
        waiting: VecDeque::new(),
        busy: HashSet::new(),
        games: Vec::new(),
    }
    .run()
}

impl Parent {
    fn run(&mut self) -> io::Result<()> {
        let mut next_match = Instant::now();
        loop {
            self.reap_games();
            let now = Instant::now();
            if self.waiting.is_empty() {
                next_match = now;
            } else if now >= next_match {
                self.start_matches(now);
                next_match = now + MATCH_INTERVAL;
            }

            let mut fds = vec![poll_fd(self.listener.as_raw_fd(), libc::POLLIN)];
            fds.extend(self.connections.values().map(|conn| conn.poll_fd(true)));

            // check for new matches and finished games even when no messages arrive
            let until_match = (!self.waiting.is_empty())
                .then(|| next_match.saturating_duration_since(Instant::now()));
            let until_reap = (!self.games.is_empty()).then_some(Duration::from_millis(20));
            let timeout = until_match.into_iter().chain(until_reap).min();
            wait_for_io(&mut fds, timeout)?;

            for fd in &fds[1..] {
                if fd.revents != 0 {
                    self.service_connection(*fd);
                }
            }

            if readable(fds[0].revents) {
                self.accept_connections();
            }
        }
    }

    fn accept_connections(&mut self) {
        // take a batch so new connections cannot starve existing clients
        for _ in 0..64 {
            match self.listener.accept() {
                Ok((stream, _)) => match Connection::new(stream) {
                    Ok(conn) => {
                        self.connections.insert(conn.stream.as_raw_fd(), conn);
                    }
                    Err(error) => eprintln!("could not configure connection: {error}"),
                },
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => {
                    eprintln!("could not accept connection: {error}");
                    break;
                }
            }
        }
    }

    fn service_connection(&mut self, fd: libc::pollfd) {
        let mut conn = self.connections.remove(&fd.fd).unwrap();

        let result = (|| -> io::Result<()> {
            if fd.revents & libc::POLLOUT != 0 {
                conn.flush()?;
            }
            if readable(fd.revents) {
                match conn.receive()? {
                    Incoming::Pending => {}
                    Incoming::Malformed => conn.send("ERR\n")?,
                    Incoming::Line(line) => self.command(fd.fd, &mut conn, &line)?,
                }
            }
            Ok(())
        })();

        if result.is_ok() {
            self.connections.insert(fd.fd, conn);
        } else {
            conn.close();
            if let Some(username) = conn.username {
                self.busy.remove(&username);
                self.waiting.retain(|&waiting_fd| waiting_fd != fd.fd);
            }
        }
    }

    fn command(&mut self, fd: RawFd, conn: &mut Connection, line: &str) -> io::Result<()> {
        if line == "LEADERBOARD" {
            return conn.send(leaderboard_response(&self.ratings));
        }

        match line.split_once(' ') {
            Some(("REGISTER", username)) if valid_username(username) => {
                conn.send(register_name(&mut self.ratings, username))
            }
            Some(("MATCHMAKE", username))
                if valid_username(username)
                    && conn.username.is_none()
                    && self.ratings.contains_key(username)
                    && !self.busy.contains(username) =>
            {
                conn.send("QUEUEING\n")?;
                conn.username = Some(username.to_owned());
                conn.ticket = Some(Ticket::new(self.ratings[username].elo));
                self.busy.insert(username.to_owned());
                self.waiting.push_back(fd);
                Ok(())
            }
            _ => conn.send("ERR\n"),
        }
    }

    fn start_matches(&mut self, now: Instant) {
        let pairs = plan_matches(
            self.waiting.iter().filter_map(|&fd| {
                let conn = &self.connections[&fd];
                conn.ready_for_game().then(|| (fd, conn.ticket.unwrap()))
            }),
            now,
        );

        for pair in pairs {
            let players = pair.map(|fd| self.connections.remove(&fd).unwrap());
            let metrics = match_metrics(players[0].ticket.unwrap(), players[1].ticket.unwrap(), now);
            match self.spawn_game(&players, &metrics) {
                Ok(child) => self.games.push(ActiveGame { child, players }),
                Err(error) => {
                    eprintln!("could not start game process: {error}");
                    for player in players {
                        self.busy.remove(player.username.as_deref().unwrap());
                        player.close();
                    }
                }
            }
        }

        self.waiting.retain(|fd| self.connections.contains_key(fd));
    }

    fn spawn_game(&self, players: &[Connection; 2], metrics: &str) -> io::Result<Child> {
        let zero = OwnedFd::from(players[0].stream.try_clone()?);
        let one = OwnedFd::from(players[1].stream.try_clone()?);

        let mut child = Command::new(&self.executable);
        child
            .args(["--mode", "multi-process", "--game-child", "--port", "0"])
            .arg("--resources")
            .arg(&self.args.resources)
            .arg("--trace-dir")
            .arg(&self.args.trace_dir)
            .arg("--max-game-ticks")
            .arg(self.args.max_game_ticks.to_string())
            .arg("--match-metrics")
            .arg(metrics);

        if let Some(dir) = &self.args.tick_stats {
            child.arg("--tick-stats").arg(dir);
        }

        child.stdin(Stdio::from(zero)).stdout(Stdio::from(one)).spawn()
    }

    fn reap_games(&mut self) {
        let mut index = 0;
        while index < self.games.len() {
            let status = match self.games[index].child.try_wait() {
                Ok(Some(status)) => status,
                Ok(None) => {
                    index += 1;
                    continue;
                }
                Err(error) => {
                    eprintln!("could not check game process: {error}");
                    index += 1;
                    continue;
                }
            };

            let game = self.games.swap_remove(index);
            let results = match status.code() {
                Some(P0_WINS) => Some([Win, Loss]),
                Some(P1_WINS) => Some([Loss, Win]),
                Some(DRAW) => Some([Draw, Draw]),
                _ => {
                    eprintln!("game process ended unexpectedly: {status}");
                    None
                }
            };

            if let Some(results) = results {
                let names = game.players.each_ref().map(|conn| conn.username.as_deref().unwrap());
                record_result(&mut self.ratings, names, results);
            }

            for (id, mut conn) in game.players.into_iter().enumerate() {
                self.busy.remove(&conn.username.take().unwrap());
                conn.ticket = None;
                if let Some(results) = results {
                    if conn.send(results[id].message()).is_ok() {
                        self.connections.insert(conn.stream.as_raw_fd(), conn);
                        continue;
                    }
                }
                conn.close();
            }
        }
    }
}

pub(super) fn run_child(args: &Args) -> i32 {
    match play_game(args) {
        Ok([Win, Loss]) => P0_WINS,
        Ok([Loss, Win]) => P1_WINS,
        Ok([Draw, Draw]) => DRAW,
        Ok(_) => 1,
        Err(error) => {
            eprintln!("game process failed: {error}");
            1
        }
    }
}

fn play_game(args: &Args) -> io::Result<[ResultForPlayer; 2]> {
    // the parent installed the two owned tcp sockets as descriptors 0 and 1
    let zero = unsafe { TcpStream::from_raw_fd(0) };
    let one = unsafe { TcpStream::from_raw_fd(1) };
    let mut players = [Connection::new(zero)?, Connection::new(one)?];

    let mut game = MatchGame::new(&args.resources);
    let mut connected = [true; 2];
    for id in 0..2 {
        let message = format!("GAME_START {id} {}\n", game.seed);
        if players[id].send(message).is_err() {
            disconnect(&players[id], &mut connected[id]);
        }
    }

    let mut deadline = Instant::now();
    let mut results = [Draw, Draw];

    for tick in 0..args.max_game_ticks {
        deadline += TICK_INTERVAL;
        let mut slots = [None; 2];

        while connected.iter().all(|&alive| alive) && Instant::now() < deadline {
            let mut fds = [players[0].poll_fd(true), players[1].poll_fd(true)];
            wait_for_io(&mut fds, Some(deadline.saturating_duration_since(Instant::now())))?;

            // leave inputs that become readable at the deadline for the next tick
            if Instant::now() >= deadline {
                break;
            }

            for id in 0..2 {
                if service_player(&mut players[id], fds[id].revents, &mut slots[id]).is_err() {
                    disconnect(&players[id], &mut connected[id]);
                }
            }
        }

        let woke_at = Instant::now();
        if let Some(outcome) = outcome_if_finished(!connected[0], !connected[1]) {
            results = outcome;
            break;
        }

        let actions = slots.map(|slot| slot.unwrap_or('E'));
        let (frame, outcome) = game.step(tick, woke_at, actions);
        for id in 0..2 {
            if players[id].send(frame.clone()).is_err() {
                disconnect(&players[id], &mut connected[id]);
            }
        }

        if let Some(outcome) = outcome {
            results = outcome;
            break;
        }

        if let Some(outcome) = outcome_if_finished(!connected[0], !connected[1]) {
            results = outcome;
            break;
        }
    }

    game.save_outputs(
        &args.trace_dir,
        args.tick_stats.as_deref(),
        args.match_metrics.as_deref().unwrap_or(""),
    );
    flush_final_frames(&mut players, &mut connected)?;
    Ok(results)
}

fn service_player(
    conn: &mut Connection,
    events: libc::c_short,
    slot: &mut Option<char>,
) -> io::Result<()> {
    if events & libc::POLLOUT != 0 {
        conn.flush()?;
    }

    if readable(events) {
        if let Incoming::Line(line) = conn.receive()? {
            if slot.is_none() {
                *slot = parse_input(&line);
            }
        }
    }

    Ok(())
}

fn disconnect(conn: &Connection, connected: &mut bool) {
    *connected = false;
    conn.close();
}

fn flush_final_frames(
    players: &mut [Connection; 2],
    connected: &mut [bool; 2],
) -> io::Result<()> {
    // hand back the sockets only after the last frame has been written
    let deadline = Instant::now() + Duration::from_millis(100);

    while Instant::now() < deadline {
        let pending = [0, 1].map(|id| connected[id] && !players[id].output.is_empty());
        if !pending[0] && !pending[1] {
            return Ok(());
        }

        let mut fds = [0, 1].map(|id| {
            if pending[id] {
                players[id].poll_fd(false)
            } else {
                poll_fd(-1, 0)
            }
        });
        wait_for_io(&mut fds, Some(deadline.saturating_duration_since(Instant::now())))?;

        for id in 0..2 {
            if pending[id] && fds[id].revents != 0 && players[id].flush().is_err() {
                disconnect(&players[id], &mut connected[id]);
            }
        }
    }

    for id in 0..2 {
        if connected[id] && !players[id].output.is_empty() {
            disconnect(&players[id], &mut connected[id]);
        }
    }
    Ok(())
}
