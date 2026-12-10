use clap::{Parser, Subcommand};
use p5_tetris::bot::{MultiPlayerBot, TetrisAction, VersusBot};
use std::io::{self, BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::PathBuf;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    server: String,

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
        Ok(Self {
            socket: BufReader::new(TcpStream::connect(address)?),
        })
    }

    fn send(&mut self, message: &str) -> io::Result<()> {
        writeln!(self.socket.get_mut(), "{message}")
    }

    fn receive(&mut self) -> io::Result<String> {
        let mut line = String::new();
        if self.socket.read_line(&mut line)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "server closed the connection",
            ));
        }

        if !line.is_ascii() || line.pop() != Some('\n') {
            return Err(protocol_error("expected an ASCII line ending in a newline"));
        }

        Ok(line)
    }

    fn register(&mut self, username: &str) -> io::Result<()> {
        validate_username(username)?;
        self.send(&format!("REGISTER {username}"))?;

        match self.receive()?.as_str() {
            "OK" => Ok(()),
            "ERR" => Err(io::Error::other("server rejected registration")),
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
        validate_username(username)?;
        self.send(&format!("MATCHMAKE {username}"))?;

        match self.receive()?.as_str() {
            "QUEUING" | "QUEUEING" => {}
            "ERR" => return Err(io::Error::other("server rejected matchmaking")),
            _ => return Err(protocol_error("expected a queue acknowledgement or ERR after MATCHMAKE")),
        }

        // wait for an opponent on the same connection
        let start = self.receive()?;
        let mut fields = start.split(' ');

        match (fields.next(), fields.next(), fields.next(), fields.next()) {
            (Some("GAME_START"), Some(player @ ("0" | "1")), Some(seed), None) => {
                let player = usize::from(player == "1");
                let seed = seed
                    .parse::<u64>()
                    .map_err(|_| protocol_error("invalid GAME_START seed"))?;

                Ok((player, seed))
            }
            _ => Err(protocol_error("expected GAME_START <player> <seed>")),
        }
    }

    fn play(&mut self, player: usize, mut bot: VersusBot) -> io::Result<&'static str> {
        let mut next_tick = 0_u64;

        loop {
            // send one move after game start and after each frame
            self.send(&format!("INPUT {}", bot.get_move().as_char()))?;

            let message = self.receive()?;
            let mut fields = message.split(' ');

            match fields.next() {
                Some("FRAME") => {
                    let (Some(tick), Some(p0), Some(p1), None) =
                        (fields.next(), fields.next(), fields.next(), fields.next())
                    else {
                        return Err(protocol_error("expected FRAME <tick> <p0> <p1>"));
                    };

                    if tick.parse::<u64>().ok() != Some(next_tick) {
                        return Err(protocol_error("unexpected FRAME tick"));
                    }

                    let actions = [parse_action(p0)?, parse_action(p1)?];

                    // use the server's applied actions and put our own action first
                    bot.update_with(&[actions[player], actions[1 - player]]);
                    next_tick += 1;
                }
                Some("GAMEOVER") => {
                    return match (fields.next(), fields.next()) {
                        (Some("WIN"), None) => Ok("WIN"),
                        (Some("LOSS"), None) => Ok("LOSS"),
                        (Some("DRAW"), None) => Ok("DRAW"),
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

fn main() -> io::Result<()> {
    let args = Args::parse();
    let mut client = Client::connect(&args.server)?;

    match args.command {
        Command::Register { username } => {
            client.register(&username)?;
            println!("OK");
            Ok(())
        }
        Command::Leaderboard => client.leaderboard(),
        Command::Matchmake {
            username,
            resources,
            search_layers,
            events,
        } => {
            let (player, seed) = client.matchmake(&username)?;
            if events {
                println!("GAME_START");
            }

            let bot = match search_layers {
                Some(layers) => VersusBot::new_for_load(&resources, seed, layers),
                None => VersusBot::new_seeded(&resources, seed),
            };
            println!("{}", client.play(player, bot)?);
            Ok(())
        }
    }
}
