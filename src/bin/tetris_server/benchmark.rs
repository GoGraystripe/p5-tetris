use super::TICK_INTERVAL;
use std::collections::{BTreeSet, VecDeque};
use std::io::{self, Write};
use std::time::{Duration, Instant};

pub(super) const MATCH_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy)]
pub(super) struct Ticket {
    elo: f64,
    queued_at: Instant,
}

impl Ticket {
    pub(super) fn new(elo: f64) -> Self {
        Self {
            elo,
            queued_at: Instant::now(),
        }
    }

    pub(super) fn allows(self, opponent: Self, now: Instant) -> bool {
        let wait = now.duration_since(self.queued_at.min(opponent.queued_at));
        let allowed_gap = 75.0 + 100.0 * wait.as_secs_f64();
        wait >= Duration::from_secs(3) || (self.elo - opponent.elo).abs() <= allowed_gap
    }
}

pub(super) fn match_metrics(zero: Ticket, one: Ticket, now: Instant) -> String {
    let gap = (zero.elo - one.elo).abs();
    let expected = 1.0 / (1.0 + 10_f64.powf(gap / 400.0));
    let fairness = 2.0 * expected;

    format!(
        "{} {} {:.6} {:.3}",
        now.duration_since(zero.queued_at).as_micros(),
        now.duration_since(one.queued_at).as_micros(),
        fairness,
        gap
    )
}

pub(super) fn plan_matches<K: Copy>(
    waiting: impl Iterator<Item = (K, Ticket)>,
    now: Instant,
) -> Vec<[K; 2]> {
    let waiting: Vec<_> = waiting.collect();

    // keep the queue order for picking players and the elo order for finding opponents
    let keys: Vec<_> = waiting
        .iter()
        .enumerate()
        .map(|(index, (_, ticket))| ((ticket.elo * 1000.0).round() as i64, index))
        .collect();
    let mut available: BTreeSet<_> = keys.iter().copied().collect();
    let mut matches = Vec::new();

    for (index, &(player, ticket)) in waiting.iter().enumerate() {
        let key = keys[index];
        if !available.remove(&key) {
            continue;
        }

        let below = available.range(..key).next_back().copied();
        let above = available.range(key..).next().copied();

        let opponent = [below, above]
            .into_iter()
            .flatten()
            .filter(|&(_, other)| ticket.allows(waiting[other].1, now))
            .min_by_key(|&(elo, other)| (elo.abs_diff(key.0), other));

        if let Some(opponent) = opponent {
            available.remove(&opponent);
            matches.push([player, waiting[opponent.1].0]);
        } else {
            available.insert(key);
        }
    }

    matches
}

pub(super) fn take_matches<T>(
    waiting: &mut VecDeque<T>,
    ticket: impl Fn(&T) -> Ticket,
    now: Instant,
) -> Vec<[T; 2]> {
    if waiting.len() < 2 {
        return Vec::new();
    }

    let pairs = plan_matches(
        waiting.iter().enumerate().map(|(index, player)| (index, ticket(player))),
        now,
    );
    if pairs.is_empty() {
        return Vec::new();
    }

    let mut players: Vec<_> = waiting.drain(..).map(Some).collect();
    let matches = pairs
        .into_iter()
        .map(|pair| pair.map(|index| players[index].take().unwrap()))
        .collect();

    waiting.extend(players.into_iter().flatten());
    matches
}

pub(super) fn write_tick_stats(
    mut output: impl Write,
    timestamps: &[Instant],
) -> io::Result<()> {
    let Some(&first) = timestamps.first() else {
        return Ok(());
    };

    for (index, pair) in timestamps.windows(2).enumerate() {
        let tick = index + 1;
        let interval = pair[1].duration_since(pair[0]).as_micros();
        let elapsed_ns = pair[1].duration_since(first).as_nanos() as i128;
        let expected_ns = tick as i128 * TICK_INTERVAL.as_nanos() as i128;
        let lateness_us = (elapsed_ns - expected_ns) / 1000;

        writeln!(output, "{tick} {interval} {lateness_us}")?;
    }

    Ok(())
}
