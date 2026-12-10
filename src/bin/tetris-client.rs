use clap::{Parser, Subcommand};
use p5_tetris::bot::{MultiPlayerBot, TetrisAction, VersusBot};
use std::io::{self, BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

#[derive(Parser)]
struct Args {
    // global so --server also works after the subcommand
    #[arg(long, global = true)]
    server: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Register {
        #[arg(long)]
        username: String,
    },
    Leaderboard,
    Matchmake {
        #[arg(long)]
        username: String,

        #[arg(long)]
        resources: PathBuf,

        #[arg(long)]
        search_layers: Option<usize>,

        #[arg(long)]
        events: bool,
    },
}

struct Client {
    socket: BufReader<TcpStream>,
}

impl Client {
    fn connect(address: &str) -> io::Result<Self> {
        // the server might still be starting up, so retry for a few seconds
        let mut tries = 0;
        let stream = loop {
            match TcpStream::connect(address) {
                Ok(stream) => break stream,
                Err(error) if tries < 50 && error.kind() == io::ErrorKind::ConnectionRefused => {
                    tries += 1;
                    thread::sleep(Duration::from_millis(100));
                }
                Err(error) => return Err(error),
            }
        };

        // inputs are tiny, so send them right away instead of batching
        stream.set_nodelay(true)?;
        Ok(Self {
            socket: BufReader::new(stream),
        })
    }

    fn send(&mut self, message: &str) -> io::Result<()> {
        // build the whole line first so it goes out in one write,
        // writeln! on a socket writes the newline as a separate packet
        let line = format!("{message}\n");
        self.socket.get_mut().write_all(line.as_bytes())
    }

    fn receive(&mut self) -> io::Result<String> {
        let mut line = String::new();
        if self.socket.read_line(&mut line)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "server closed the connection",
            ));
        }

        // accept \n or \r\n and ignore trailing spaces
        let line = line.trim_end_matches(['\n', '\r', ' ']).to_string();
        Ok(line)
    }

    // returns true for OK and false for ERR
    fn register(&mut self, username: &str) -> io::Result<bool> {
        validate_username(username)?;
        self.send(&format!("REGISTER {username}"))?;

        match self.receive()?.as_str() {
            "OK" => Ok(true),
            "ERR" => Ok(false),
            _ => Err(protocol_error("expected OK or ERR after REGISTER")),
        }
    }

    fn leaderboard(&mut self) -> io::Result<()> {
        self.send("LEADERBOARD")?;

        let header = self.receive()?;
        let count = header
            .strip_prefix("LEADERBOARD ")
            .and_then(|count| count.parse::<usize>().ok())
            .ok_or_else(|| protocol_error("expected LEADERBOARD <count>"))?;

        println!("{header}");
        for _ in 0..count {
            println!("{}", self.receive()?);
        }

        Ok(())
    }

    fn matchmake(&mut self, username: &str) -> io::Result<(usize, u64)> {
        // the server only matchmakes registered bots, so register first,
        // ERR here just means the name was registered before
        self.register(username)?;
        self.send(&format!("MATCHMAKE {username}"))?;

        match self.receive()?.as_str() {
            "QUEUING" | "QUEUEING" => {}
            "ERR" => return Err(io::Error::other("server rejected matchmaking")),
            _ => return Err(protocol_error("expected a queue acknowledgement or ERR after MATCHMAKE")),
        }

        // wait for an opponent on the same connection
        loop {
            let start = self.receive()?;
            let mut fields = start.split(' ');

            match (fields.next(), fields.next(), fields.next()) {
                (Some("GAME_START"), Some(player @ ("0" | "1")), seed) => {
                    let player = usize::from(player == "1");
                    return Ok((player, parse_seed(seed)));
                }
                // repeated queue messages are fine while we wait
                (Some("QUEUING" | "QUEUEING"), None, None) => {}
                _ => return Err(protocol_error("expected GAME_START <player> <seed>")),
            }
        }
    }

    fn play(&mut self, player: usize, mut bot: VersusBot) -> io::Result<&'static str> {
        loop {
            // send one move after game start and after each frame
            self.send(&format!("INPUT {}", bot.get_move().as_char()))?;

            let message = self.receive()?;
            let mut fields = message.split(' ');

            match fields.next() {
                Some("FRAME") => {
                    // the server's tick number is not needed, the frames come in order
                    let (Some(_tick), Some(p0), Some(p1), None) =
                        (fields.next(), fields.next(), fields.next(), fields.next())
                    else {
                        return Err(protocol_error("expected FRAME <tick> <p0> <p1>"));
                    };

                    let actions = [parse_action(p0)?, parse_action(p1)?];

                    // use the server's applied actions and put our own action first
                    bot.update_with(&[actions[player], actions[1 - player]]);
                }
                // the README uses both spellings, so accept either one
                Some("GAMEOVER" | "GAME_OVER") => {
                    return match fields.next() {
                        Some("WIN") => Ok("WIN"),
                        Some("LOSS") => Ok("LOSS"),
                        Some("DRAW") => Ok("DRAW"),
                        _ => Err(protocol_error("expected GAMEOVER WIN, LOSS, or DRAW")),
                    };
                }
                _ => return Err(protocol_error("expected FRAME or GAMEOVER")),
            }
        }
    }
}

fn parse_action(action: &str) -> io::Result<TetrisAction> {
    match action {
        "C" => Ok(TetrisAction::C),
        "W" => Ok(TetrisAction::W),
        "L" => Ok(TetrisAction::L),
        "R" => Ok(TetrisAction::R),
        "D" => Ok(TetrisAction::D),
        "H" => Ok(TetrisAction::H),
        "E" => Ok(TetrisAction::E),
        _ => Err(protocol_error("invalid FRAME action")),
    }
}

// the seed only feeds the bot, so an odd seed should not stop the game
fn parse_seed(seed: Option<&str>) -> u64 {
    match seed.map(|seed| seed.parse::<u128>()) {
        Some(Ok(seed)) => seed as u64,
        _ => 0,
    }
}

fn validate_username(username: &str) -> io::Result<()> {
    if username.len() <= 32
        && username.is_ascii()
        && !username.trim().is_empty()
        && !username.contains(['\r', '\n'])
    {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "username must be 1 to 32 ASCII characters on one line and cannot be blank",
        ))
    }
}

fn protocol_error(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn run(args: Args) -> io::Result<()> {
    let Some(server) = args.server else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "--server <host:port> is required"));
    };
    let mut client = Client::connect(&server)?;

    match args.command {
        Command::Register { username } => {
            // print the server's reply, ERR also exits with an error code
            if client.register(&username)? {
                println!("OK");
                Ok(())
            } else {
                println!("ERR");
                std::process::exit(1);
            }
        }
        Command::Leaderboard => client.leaderboard(),
        Command::Matchmake {
            username,
            resources,
            search_layers,
            events,
        } => {
            // our bot does not explore randomly, so the seed is not needed
            let (player, _seed) = client.matchmake(&username)?;
            if events {
                println!("GAME_START");
            }

            let bot = match search_layers {
                Some(layers) => VersusBot::new_for_load(&resources, layers),
                None => VersusBot::new(&resources),
            };
            println!("{}", client.play(player, bot)?);
            Ok(())
        }
    }
}

fn main() {
    let args = Args::parse();
    match run(args) {
        Ok(()) => {}
        Err(error) => {
            eprintln!("tetris-client: {error}");
            std::process::exit(1);
        }
    }
}
