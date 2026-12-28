//! Rewinds through virtax's public SDK, counted, timed, and checked from
//! inside the machine each time.
//!
//! `clean` takes one point of a running machine and puts it back many times
//! over; before each time the machine writes files, memory and a process of
//! its own, and after each it must have none of them.
//! `rates` runs two loops for the same time, one after the other: a machine
//! made from the point, used and removed, and the same machine rewound.
//! `refusals` brings about each reason a machine is not put back.
//! `hunt` gives a loaded Redis random commands, each case from the same
//! memory, until one ends it.

mod bed;
mod count;
mod hunt;
mod redis;
mod refusals;

use anyhow::{Context as _, Result, ensure};
use clap::Parser;
use std::time::{Duration, Instant};

use bed::{Bed, ran};
use count::Times;

/// How the machine is as it was at its point again.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum Reset {
    /// The machine is put back where it runs.
    Rewind,
    /// A new machine is made from the point, and removed after.
    Fresh,
}

impl Reset {
    fn said(self) -> &'static str {
        match self {
            Self::Rewind => "rewind",
            Self::Fresh => "a new machine from the point",
        }
    }
}

#[derive(Parser)]
enum Bench {
    /// Put one machine back this many times, each checked.
    Clean {
        #[arg(long, default_value_t = 100)]
        rounds: usize,
        /// What the machine writes before each rewind, in MiB of memory.
        #[arg(long, default_value_t = 4)]
        writes: usize,
        /// Where the result goes, as JSON.
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// Resets per second: a new machine from the point, and a rewind.
    Rates {
        #[arg(long, default_value_t = 20)]
        seconds: u64,
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// Each reason a machine is not put back, brought about on purpose.
    Refusals {
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// Random commands to a loaded Redis, reset after each case, until one
    /// ends it.
    Hunt {
        #[arg(long, default_value_t = 60)]
        seconds: u64,
        #[arg(long, value_enum, default_value_t = Reset::Rewind)]
        reset: Reset,
        #[arg(long, default_value_t = 1)]
        seed: u64,
        /// How many keys the server holds at the point.
        #[arg(long, default_value_t = 200_000)]
        keys: usize,
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let bench = Bench::parse();
    if let Bench::Refusals { out } = bench {
        // Each has a machine of its own.
        return said(&refusals::refusals().await?, out);
    }
    let bed = match bench {
        Bench::Hunt { .. } => Bed::make(hunt::IMAGE, hunt::RUNS, "true").await?,
        _ => {
            let up = "until [ -s /run/count ]; do sleep 0.01; done";
            Bed::make(bed::IMAGE, bed::COUNTS, up).await?
        }
    };
    let (measured, out) = match bench {
        Bench::Refusals { .. } => return Ok(()),
        Bench::Clean {
            rounds,
            writes,
            out,
        } => (clean(&bed, rounds, writes).await, out),
        Bench::Rates { seconds, out } => (rates(&bed, Duration::from_secs(seconds)).await, out),
        Bench::Hunt {
            seconds,
            reset,
            seed,
            keys,
            out,
        } => {
            let asked = hunt::Asked {
                reset,
                span: Duration::from_secs(seconds),
                seed,
                keys,
            };
            (hunt::hunt(&bed, &asked).await, out)
        }
    };
    // The bed goes whether or not the measuring went well.
    let gone = bed.remove().await;
    let measured = measured?;
    gone?;
    said(&measured, out)
}

/// Writes a result where it was asked for, and shows it.
fn said(measured: &serde_json::Value, out: Option<std::path::PathBuf>) -> Result<()> {
    let text = serde_json::to_string_pretty(measured)?;
    if let Some(out) = out {
        std::fs::write(&out, format!("{text}\n"))
            .with_context(|| format!("cannot write {}", out.display()))?;
    }
    println!("{text}");
    Ok(())
}

/// What the machine says of itself: its boot, its clock process's count, and
/// whether anything of a round is there.
const SAYS: &str = "cat /proc/sys/kernel/random/boot_id /run/count; \
    ls /root/of-a-round /run/of-a-round /etc/of-a-round 2>/dev/null; \
    ps | grep -c '[o]f-a-round-process'; echo said";

/// The end of it when nothing of a round is there, and when all is.
const NONE_LEFT: &str = "0 said";
const LEFT: &str = "/etc/of-a-round /root/of-a-round /run/of-a-round 1 said";

/// What a round leaves: files under / and in memory, a file of the image
/// written over, and a process.
fn leaves(writes: usize) -> String {
    format!(
        "echo x >/root/of-a-round; echo x >/etc/of-a-round; echo changed >/etc/hostname; \
         dd if=/dev/urandom of=/run/of-a-round bs=1M count={writes} 2>/dev/null; \
         sh -c 'sleep 1000; : of-a-round-process' >/dev/null 2>&1 </dev/null & \
         test -s /run/of-a-round && echo left"
    )
}

struct Said {
    boot: String,
    count: u64,
    rest: String,
}

fn read(said: &str) -> Result<Said> {
    let mut lines = said.lines();
    let boot = lines.next().context("no boot id")?.to_owned();
    let count = lines
        .next()
        .context("no count")?
        .parse()
        .context("the count is no number")?;
    Ok(Said {
        boot,
        count,
        rest: lines.collect::<Vec<_>>().join(" "),
    })
}

async fn clean(bed: &Bed, rounds: usize, writes: usize) -> Result<serde_json::Value> {
    let machine = bed.client.machine(&bed.machine);
    let hostname = ran(&machine, "cat /etc/hostname").await?;
    // The kernel draws its boot's id when it is first read: before the point.
    ran(&machine, SAYS).await?;
    let point = machine.capture().name("rewind-bench").wait().await?;
    let then = read(&ran(&machine, SAYS).await?)?;
    let vmm = bed::process(&bed.machine);
    let leaves = leaves(writes);
    let (mut calls, mut held, mut first) = (Times::new(), Times::new(), Times::new());
    let mut pages = Vec::with_capacity(rounds);
    for round in 1..=rounds {
        let left = ran(&machine, &leaves).await?;
        ensure!(
            left.trim() == "left",
            "round {round}: nothing was left: {left}"
        );
        let left = read(&ran(&machine, SAYS).await?)?.rest;
        ensure!(
            left == LEFT,
            "round {round}: the check does not see what was left: {left}"
        );
        let from = Instant::now();
        let rewound = machine
            .rewind()
            .await
            .with_context(|| format!("round {round}"))?;
        calls.took(from.elapsed());
        let now = ran(&machine, SAYS).await?;
        first.took(from.elapsed());
        held.took(rewound.held_still);
        pages.push(rewound.pages);
        ensure!(rewound.point == point.id, "round {round}: another point");
        let now = read(&now)?;
        ensure!(
            now.boot == then.boot,
            "round {round}: the machine booted again"
        );
        ensure!(
            now.rest == NONE_LEFT,
            "round {round}: something of the round is still there: {}",
            now.rest
        );
        // The clock process goes on from its count at the point: were its
        // memory not put back, it would be further each round.
        ensure!(
            now.count <= then.count + 100,
            "round {round}: the process counts on from {}, not {}",
            now.count,
            then.count
        );
        ensure!(
            ran(&machine, "cat /etc/hostname").await? == hostname,
            "round {round}: a file of the image is not what it was"
        );
        if round % 100 == 0 {
            eprintln!("{round} of {rounds} clean");
        }
    }
    ensure!(
        vmm == bed::process(&bed.machine),
        "the machine changed its process"
    );
    bed.client.point(&point.id).remove().await?;
    pages.sort_unstable();
    Ok(serde_json::json!({
        "rounds": rounds,
        "clean": rounds,
        "written_mib": writes,
        "vmm_process": vmm.map_or("not seen from here", |_| "the same throughout"),
        "pages_median": pages.get(pages.len() / 2),
        "held_still_ms": held.said(),
        "call_ms": calls.said(),
        "until_first_exec_ms": first.said(),
    }))
}

async fn rates(bed: &Bed, span: Duration) -> Result<serde_json::Value> {
    let machine = bed.client.machine(&bed.machine);
    let point = machine.capture().name("rewind-bench").wait().await?;
    let mut fresh = Times::new();
    let from = Instant::now();
    while from.elapsed() < span {
        let begun = Instant::now();
        let made = bed.fresh(&point.id).await?;
        ran(&made, "true").await?;
        bed::gone(&made).await?;
        fresh.took(begun.elapsed());
    }
    let fresh_rate = fresh.len() as f64 / from.elapsed().as_secs_f64();
    let mut rewinds = Times::new();
    let from = Instant::now();
    while from.elapsed() < span {
        let begun = Instant::now();
        machine.rewind().await?;
        ran(&machine, "true").await?;
        rewinds.took(begun.elapsed());
    }
    let rewind_rate = rewinds.len() as f64 / from.elapsed().as_secs_f64();
    bed.client.point(&point.id).remove().await?;
    Ok(serde_json::json!({
        "seconds_each": span.as_secs(),
        "start_from_a_point": { "per_second": fresh_rate, "ms": fresh.said() },
        "rewind": { "per_second": rewind_rate, "ms": rewinds.said() },
    }))
}
