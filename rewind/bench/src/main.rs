//! Rewinds through virtax's public SDK, counted, timed, and checked from
//! inside the machine each time.
//!
//! `clean` takes one point of a running machine and puts it back many times
//! over; before each time the machine writes files, memory and a process of
//! its own, and after each it must have none of them.
//! `rates` resets by turns in two ways, with the same work after each reset:
//! a machine made from the point, used and removed, and one rewound.
//! `curve` times a rewind by the pages written before it, and by the size
//! of the machine's memory.
//! `soak` puts a machine back for a long time while another loads its net
//! and a third is captured and forked, and watches what the host holds.
//! `disk` has a machine write to its disks, puts it back, and reads every
//! file back from them.
//! `tree` has three machines go to random points of the tree they grow, their
//! own and each other's, and looks each over whole.
//! `branches` times a machine that goes from one point to another beside it.
//! `after` has a machine that was put back use a connection open at its
//! point, be forked, hibernate and wake.
//! `moves` has one move to another worker after each rewind, and back.
//! `kills` ends the worker, the storage server or the vmm while a rewind goes
//! on, and looks at what runs after.
//! `refusals` brings about each reason a machine is not put back.
//! `summary` writes the README's tables from the result files.
//! `crash` ends a loaded Redis and brings it back, counted on the screen.
//! `hunt` gives a loaded Redis random commands, each case from the same
//! memory, until one ends it.

mod after;
mod bed;
mod branches;
mod clean;
mod count;
mod crash;
mod curve;
mod disk;
mod hunt;
mod kills;
mod moves;
mod rates;
mod redis;
mod refusals;
mod search;
mod soak;
mod summary;
mod tree;

use anyhow::{Context as _, Result};
use clap::Parser;
use std::time::Duration;

use bed::Bed;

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
        /// Only new machines from the point: what a virtax without rewinds
        /// can be asked for.
        #[arg(long)]
        no_rewind: bool,
        /// What the command after each reset writes, in MiB of memory.
        #[arg(long, default_value_t = 4)]
        writes: usize,
        /// How many resets go on at once, each of a machine of its own.
        #[arg(long, default_value_t = 1)]
        at_once: usize,
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// How long a rewind takes by what was written, and by memory size.
    Curve {
        #[arg(long, default_value_t = 20)]
        rounds: usize,
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// Checked rewinds for a long time beside a loaded net and other
    /// machines' captures and forks.
    Soak {
        #[arg(long, default_value_t = 60)]
        seconds: u64,
        /// The host's reader of what the module holds, virtax-module-look.
        #[arg(long)]
        look: std::path::PathBuf,
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// What a machine wrote to its disks, undone and read back.
    Disk {
        #[arg(long, default_value_t = 100)]
        rounds: usize,
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// Three machines go to any point of a tree of them, each looked over.
    Tree {
        #[arg(long, default_value_t = 100)]
        rounds: usize,
        /// How many points the tree has at most.
        #[arg(long, default_value_t = 10)]
        points: usize,
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// How long going from one branch to another takes, by what each wrote.
    Branches {
        #[arg(long, default_value_t = 20)]
        rounds: usize,
        /// Leaves out the rows that write more than this to the disk.
        #[arg(long, default_value_t = 256)]
        most_mib: u64,
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// A search through the states of a loaded Redis: every step tries
    /// changes from a state found earlier, and keeps the best as a point.
    Search {
        #[arg(long, default_value_t = 30)]
        steps: usize,
        /// How many changes each step tries from its state; the best is kept.
        #[arg(long, default_value_t = 8)]
        tries: usize,
        #[arg(long, value_enum, default_value_t = Reset::Rewind)]
        reset: Reset,
        #[arg(long, default_value_t = 200_000)]
        keys: usize,
        #[arg(long, default_value_t = 1)]
        seed: u64,
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// What a machine that was put back can still do.
    After {
        #[arg(long, default_value_t = 10)]
        rounds: usize,
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// A machine moved to another worker after each rewind, looked over there
    /// and put back again: for a cluster of two workers.
    Moves {
        #[arg(long, default_value_t = 20)]
        rounds: usize,
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// Rewinds cut short by killing what makes them, at random moments.
    Kills {
        #[arg(long, default_value_t = 30)]
        rounds: usize,
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// Each reason a machine is not put back, brought about on purpose.
    Refusals {
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// Writes the README's tables from the result files, between their marks.
    Summary {
        #[arg(long, default_value = "rewind/results")]
        results: std::path::PathBuf,
        #[arg(long, default_value = "README.md")]
        readme: std::path::PathBuf,
    },
    /// End a loaded Redis with one command and bring it back, counted on the
    /// screen.
    Crash {
        #[arg(long, default_value_t = 20)]
        seconds: u64,
        #[arg(long, value_enum, default_value_t = Reset::Rewind)]
        reset: Reset,
        #[arg(long, default_value_t = 200_000)]
        keys: usize,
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
        /// The server: an image with redis-server and redis-cli in it.
        #[arg(long, default_value = hunt::IMAGE)]
        image: String,
        /// Draws from the commands of today's servers too.
        #[arg(long)]
        wide: bool,
        /// Says each case as it is played.
        #[arg(long)]
        say: bool,
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let bench = Bench::parse();
    // These make the machines they need themselves.
    let bench = match bench {
        Bench::Summary { results, readme } => return summary::write(&results, &readme),
        Bench::Refusals { out } => return said(&refusals::refusals().await?, out),
        Bench::After { rounds, out } => return said(&after::after(rounds).await?, out),
        Bench::Kills { rounds, out } => return said(&kills::kills(rounds).await?, out),
        Bench::Curve { rounds, out } => return said(&curve::curve(rounds).await?, out),
        Bench::Soak { seconds, look, out } => {
            let soaked = soak::soak(Duration::from_secs(seconds), &look).await?;
            return said(&soaked, out);
        }
        bench => bench,
    };
    let bed = match bench {
        Bench::Hunt { ref image, .. } => Bed::make(image, hunt::RUNS, "true").await?,
        Bench::Crash { .. } | Bench::Search { .. } => {
            Bed::make(hunt::IMAGE, hunt::RUNS, "true").await?
        }
        Bench::Disk { .. } | Bench::Tree { .. } | Bench::Branches { .. } | Bench::Moves { .. } => {
            let up = "until [ -s /run/count ]; do sleep 0.01; done";
            let size = bed::size()?;
            Bed::with(bed::IMAGE, bed::COUNTS, up, bed::Root::OnDisk, size).await?
        }
        _ => {
            let up = "until [ -s /run/count ]; do sleep 0.01; done";
            Bed::make(bed::IMAGE, bed::COUNTS, up).await?
        }
    };
    let (measured, out) = match bench {
        Bench::Refusals { .. }
        | Bench::After { .. }
        | Bench::Kills { .. }
        | Bench::Curve { .. }
        | Bench::Soak { .. }
        | Bench::Summary { .. } => return Ok(()),
        Bench::Disk { rounds, out } => (disk::disk(&bed, rounds).await, out),
        Bench::Moves { rounds, out } => (moves::moves(&bed, rounds).await, out),
        Bench::Branches {
            rounds,
            most_mib,
            out,
        } => (branches::branches(&bed, rounds, most_mib).await, out),
        Bench::Tree {
            rounds,
            points,
            out,
        } => (tree::tree(&bed, rounds, points).await, out),
        Bench::Clean {
            rounds,
            writes,
            out,
        } => (clean::clean(&bed, rounds, writes).await, out),
        Bench::Rates {
            seconds,
            no_rewind,
            writes,
            at_once,
            out,
        } => {
            let asked = rates::Asked {
                span: Duration::from_secs(seconds),
                writes,
                at_once,
                rewinds: !no_rewind,
            };
            (rates::rates(&bed, &asked).await, out)
        }
        Bench::Crash {
            seconds,
            reset,
            keys,
            out,
        } => {
            let span = Duration::from_secs(seconds);
            (crash::crash(&bed, reset, span, keys).await, out)
        }
        Bench::Search {
            steps,
            tries,
            reset,
            keys,
            seed,
            out,
        } => (
            search::search(&bed, (steps, tries), reset, keys, seed).await,
            out,
        ),
        Bench::Hunt {
            seconds,
            reset,
            seed,
            keys,
            image,
            wide,
            say,
            out,
        } => {
            let asked = hunt::Asked {
                reset,
                span: Duration::from_secs(seconds),
                seed,
                keys,
                image,
                wide,
                say,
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
    let mut measured = measured.clone();
    if let Some(measured) = measured.as_object_mut()
        && !measured.contains_key("root")
    {
        let root = bed::Root::asked()?.said();
        measured.insert("root".to_owned(), root.into());
    }
    let text = serde_json::to_string_pretty(&measured)?;
    if let Some(out) = out {
        std::fs::write(&out, format!("{text}\n"))
            .with_context(|| format!("cannot write {}", out.display()))?;
    }
    println!("{text}");
    Ok(())
}
