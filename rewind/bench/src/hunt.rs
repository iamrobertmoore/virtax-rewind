//! A reset loop on a real server: Redis, loaded with data once, is given
//! random commands case after case, and each case begins from the very same
//! memory. A case that ends the server is played again from that memory, and
//! cut down to the commands that matter.

use anyhow::{Context as _, Result, ensure};
use std::time::{Duration, Instant};
use tokio_stream::StreamExt as _;
use virtax::{MachineHandle, PointId, TunnelTo};

use crate::Reset;
use crate::bed::{Bed, ran};
use crate::count::Times;
use crate::redis::{self, Command};

pub const IMAGE: &str = "docker.io/library/redis:7.0.9";
/// The server, and something after it that keeps the machine when it ends.
pub const RUNS: &str = "redis-server --save '' --appendonly no --enable-debug-command yes --crash-memcheck-enabled no --logfile /run/redis.log; sleep 1000000";

/// What the server holds when the point is taken.
const LOADS: &str = "until redis-cli ping >/dev/null 2>&1; do sleep 0.05; done; \
    redis-cli debug populate KEYS key 100 >/dev/null; \
    redis-cli set str hello >/dev/null; redis-cli set num 41 >/dev/null; \
    redis-cli rpush list a b c >/dev/null; redis-cli sadd set a b 7 >/dev/null; \
    redis-cli hset hash a 1 b 2 >/dev/null; redis-cli zadd zset 1 a 2 b >/dev/null; \
    redis-cli xadd stream 1-1 a b >/dev/null; redis-cli dbsize";

/// The commands of a case.
const COMMANDS: usize = 24;

#[derive(Debug, PartialEq)]
pub enum Ended {
    /// Every command was answered.
    Answered,
    /// The server went away with some of them unanswered. Which of them ended
    /// it is not known by that: the replies to commands that came together
    /// are written together, after the last of them.
    Gone,
}

pub async fn play(machine: &MachineHandle, case: &[Command]) -> Result<Ended> {
    let sent: Vec<u8> = case
        .iter()
        .flat_map(|command| redis::written(command))
        .collect();
    // What is sent is kept open until the case is over: its end would have
    // the server hang up. Left open after that, it would hold the machine's
    // vmm when the machine is stopped.
    let (_over, until_over) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
    let sent =
        tokio_stream::iter([sent]).chain(tokio_stream::wrappers::ReceiverStream::new(until_over));
    let to = TunnelTo::Port {
        port: 6379,
        address: None,
    };
    let mut answers = machine.tunnel(to, sent).await?;
    let (mut came, mut answered) = (Vec::new(), 0);
    while answered < case.len() {
        match tokio::time::timeout(Duration::from_secs(10), answers.next())
            .await
            .with_context(|| format!("no answer to {:?}", case[answered]))?
        {
            Some(answer) => {
                came.extend(answer.context("the tunnel broke, which says nothing of the server")?)
            }
            None => return Ok(Ended::Gone),
        }
        let mut at = 0;
        while let Some(long) = redis::reply(&came[at..]) {
            at += long;
            answered += 1;
        }
        came.drain(..at);
    }
    Ok(Ended::Answered)
}

/// Fills the server, once it answers: how many keys it has then.
pub async fn loaded(machine: &MachineHandle, keys: usize) -> Result<String> {
    let has = ran(machine, &LOADS.replace("KEYS", &keys.to_string())).await?;
    Ok(has.trim().to_owned())
}

/// What the server wrote as it ended.
pub async fn wrote(machine: &MachineHandle) -> Result<Vec<String>> {
    let log = ran(
        machine,
        "sleep 0.3; grep -E 'ASSERTION|crashed by signal|==>|BUG REPORT START' /run/redis.log | head -4",
    )
    .await?;
    Ok(log.lines().map(str::to_owned).collect())
}

pub struct Asked {
    pub reset: Reset,
    pub span: Duration,
    pub seed: u64,
    pub keys: usize,
    pub image: String,
    pub wide: bool,
    /// Whether each case is said as it is played.
    pub say: bool,
}

/// The commands on a line, as far as they fit.
fn line(case: &[Command]) -> String {
    let all: Vec<_> = case.iter().map(|command| command.join(" ")).collect();
    let all = all.join("; ");
    match all.char_indices().nth(90) {
        Some((at, _)) => format!("{}...", all[..at].escape_debug()),
        None => all.escape_debug().to_string(),
    }
}

pub async fn hunt(bed: &Bed, asked: &Asked) -> Result<serde_json::Value> {
    let machine = bed.client.machine(&bed.machine);
    let loaded = loaded(&machine, asked.keys).await?;
    let point = machine.capture().name("rewind-hunt").wait().await?;
    let mut hunted = Hunted {
        bed,
        point: &point.id,
        reset: asked.reset,
        times: Times::new(),
        say: asked.say,
    };
    let from = Instant::now();
    let mut cases = 0u64;
    let mut found = None;
    while from.elapsed() < asked.span && found.is_none() {
        let seed = asked.seed + cases;
        let case = redis::case(seed, COMMANDS, asked.wide);
        cases += 1;
        if asked.say {
            eprintln!("case {seed}: {}", line(&case));
        }
        if hunted.played(&case).await? == Ended::Gone {
            found = Some((seed, case, from.elapsed(), cases));
        }
    }
    let rate = cases as f64 / from.elapsed().as_secs_f64();
    let found = match found {
        None => serde_json::Value::Null,
        Some((seed, case, took, after)) => {
            eprintln!("case {seed}, the {after}th, ended the server; it is cut down");
            let (least, tries) = hunted.cut(&case).await?;
            let again = 10;
            for _ in 0..again {
                let ended = hunted.played(&least).await?;
                ensure!(
                    ended == Ended::Gone,
                    "played again, it did not end the server"
                );
            }
            serde_json::json!({
                "seed": seed,
                "after_cases": after,
                "after_seconds": took.as_secs_f64(),
                "played_again_the_same": again,
                "cut_down_in": tries,
                "commands": least.iter().map(|command| command.join(" ")).collect::<Vec<_>>(),
                "log": hunted.log(&least).await?,
            })
        }
    };
    bed.client.point(&point.id).remove().await?;
    Ok(serde_json::json!({
        "image": asked.image,
        "wide": asked.wide,
        "seeds_from": asked.seed,
        "keys": loaded,
        "reset": asked.reset.said(),
        "cases": cases,
        "cases_per_second": rate,
        "case_ms": hunted.times.said(),
        "found": found,
    }))
}

struct Hunted<'a> {
    bed: &'a Bed,
    point: &'a PointId,
    reset: Reset,
    times: Times,
    say: bool,
}

impl Hunted<'_> {
    /// Plays `case` from the point's memory, and leaves the machine for the
    /// next.
    async fn played(&mut self, case: &[Command]) -> Result<Ended> {
        let from = Instant::now();
        let ended = match self.reset {
            Reset::Rewind => {
                let machine = self.bed.client.machine(&self.bed.machine);
                let ended = play(&machine, case).await?;
                machine.rewind().await?;
                ended
            }
            Reset::Fresh => {
                let fresh = self.bed.fresh(self.point).await?;
                let ended = play(&fresh, case).await?;
                crate::bed::gone(&fresh).await?;
                ended
            }
        };
        self.times.took(from.elapsed());
        Ok(ended)
    }

    /// The fewest of the case's commands that still end the server, left out
    /// one at a time, and how many plays that took.
    async fn cut(&mut self, case: &[Command]) -> Result<(Vec<Command>, usize)> {
        let mut least = case.to_vec();
        let (mut at, mut tries) = (0, 0);
        while at < least.len() {
            let mut fewer = least.clone();
            fewer.remove(at);
            tries += 1;
            match self.played(&fewer).await? {
                Ended::Gone => least = fewer,
                Ended::Answered => at += 1,
            }
            if self.say {
                eprintln!("{} of them left: {}", least.len(), line(&least));
            }
        }
        Ok((least, tries))
    }

    /// What the server wrote as `case` ended it.
    async fn log(&mut self, case: &[Command]) -> Result<Vec<String>> {
        let machine = self.bed.client.machine(&self.bed.machine);
        ensure!(
            play(&machine, case).await? == Ended::Gone,
            "the server goes on"
        );
        let log = wrote(&machine).await?;
        machine.rewind().await?;
        Ok(log)
    }
}
