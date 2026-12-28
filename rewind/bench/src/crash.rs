//! A loaded Redis is ended by one command and brought back with its keys,
//! over and over, and counted on the screen: by a rewind, or by a new
//! machine from the point. Two of these beside each other show the
//! difference.

use std::fmt::Write as _;
use std::io::Write as _;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use virtax::MachineHandle;

use crate::Reset;
use crate::bed::{self, Bed, ran};
use crate::count::Times;
use crate::hunt::{Ended, loaded, play, wrote};

/// CVE-2023-28425, which Redis 7.0.9 has and 7.0.10 has not.
const ENDS_IT: [&str; 7] = ["MSETNX", "new", "-1", "new", "-1", "new", "7"];

/// How often the vmm's process is looked for: it takes a look at every
/// process of the host.
const LOOKS: Duration = Duration::from_millis(500);

pub async fn crash(
    bed: &Bed,
    reset: Reset,
    span: Duration,
    keys: usize,
) -> Result<serde_json::Value> {
    let ends_it = [ENDS_IT.map(str::to_owned).to_vec()];
    let mut machine = bed.client.machine(&bed.machine);
    let had = loaded(&machine, keys).await?;
    let point = machine.capture().name("rewind-crash").wait().await?.id;
    let mut shown = Shown {
        reset,
        had: had.clone(),
        crash: Vec::new(),
        process: bed::process(&bed.machine),
        back: 0,
        last: None,
    };
    shown.draw()?;
    // What the server says of its end, once: reading it takes a while.
    ensure!(play(&machine, &ends_it).await? == Ended::Gone);
    let crash = wrote(&machine).await?;
    shown.crash = crash.iter().map(|line| what(line)).collect();
    machine.rewind().await?;
    if matches!(reset, Reset::Fresh) {
        machine = bed.fresh(&point).await?;
    }

    let mut times = Times::new();
    let (from, mut looked) = (Instant::now(), Instant::now());
    while from.elapsed() < span {
        ensure!(
            play(&machine, &ends_it).await? == Ended::Gone,
            "the server goes on"
        );
        let begun = Instant::now();
        let dead = match reset {
            Reset::Rewind => {
                machine.rewind().await?;
                None
            }
            Reset::Fresh => {
                let fresh = bed.fresh(&point).await?;
                Some(std::mem::replace(&mut machine, fresh))
            }
        };
        let has = ran(&machine, "redis-cli dbsize").await?;
        times.took(begun.elapsed());
        ensure!(has.trim() == had, "it came back with {has} keys, not {had}");
        shown.back += 1;
        shown.last = Some(begun.elapsed());
        if dead.is_some() || looked.elapsed() > LOOKS {
            shown.process = process(&machine).await?;
            looked = Instant::now();
        }
        shown.draw()?;
        if let Some(dead) = dead {
            bed::gone(&dead).await?;
        }
    }
    let per_second = times.len() as f64 / from.elapsed().as_secs_f64();
    if matches!(reset, Reset::Fresh) {
        bed::gone(&machine).await?;
    }
    bed.client.point(&point).remove().await?;
    Ok(serde_json::json!({
        "reset": reset.said(),
        "keys": had,
        "seconds": span.as_secs(),
        "brought_back": times.len(),
        "per_second": per_second,
        "until_dbsize_ms": times.said(),
    }))
}

async fn process(machine: &MachineHandle) -> Result<Option<u32>> {
    Ok(bed::process(&machine.get().await?.id))
}

struct Shown {
    reset: Reset,
    had: String,
    crash: Vec<String>,
    process: Option<u32>,
    back: usize,
    last: Option<Duration>,
}

impl Shown {
    /// Draws the whole of it over what was there.
    fn draw(&self) -> Result<()> {
        let title = match self.reset {
            Reset::Rewind => "vx machine rewind",
            Reset::Fresh => "a new machine from the point",
        };
        let colour = match self.reset {
            Reset::Rewind => 32,
            Reset::Fresh => 33,
        };
        let mut all = format!("\x1b[H\x1b[1m{title}\x1b[0m\x1b[K\n\x1b[K\n");
        for line in large(self.back) {
            writeln!(all, "\x1b[{colour}m{line}\x1b[0m\x1b[K")?;
        }
        writeln!(
            all,
            "\x1b[K\ncrashed Redis servers brought back\x1b[K\n\x1b[K"
        )?;
        for line in &self.crash {
            writeln!(all, "\x1b[31m{line}\x1b[0m\x1b[K")?;
        }
        writeln!(all, "\x1b[K")?;
        if let Some(last) = self.last {
            writeln!(
                all,
                "DBSIZE {} again after {:.0} ms\x1b[K",
                self.had,
                last.as_secs_f64() * 1e3
            )?;
        }
        if let Some(process) = self.process {
            writeln!(all, "vmm process {process}\x1b[K")?;
        }
        all.push_str("\x1b[J");
        let mut out = std::io::stdout().lock();
        out.write_all(all.as_bytes())?;
        out.flush()?;
        Ok(())
    }
}

/// The digits as they are drawn, three wide and five high.
const DIGITS: [[&str; 5]; 10] = [
    ["███", "█ █", "█ █", "█ █", "███"],
    [" █ ", "██ ", " █ ", " █ ", "███"],
    ["███", "  █", "███", "█  ", "███"],
    ["███", "  █", "███", "  █", "███"],
    ["█ █", "█ █", "███", "  █", "  █"],
    ["███", "█  ", "███", "  █", "███"],
    ["███", "█  ", "███", "█ █", "███"],
    ["███", "  █", "  █", "  █", "  █"],
    ["███", "█ █", "███", "█ █", "███"],
    ["███", "█ █", "███", "  █", "███"],
];

/// How wide a terminal the whole of it fits.
const COLUMNS: usize = 46;

/// What a line of the server's log says, without its time and process.
fn what(line: &str) -> String {
    let said = line.split_once(" # ").map_or(line, |(_, said)| said);
    said.chars().take(COLUMNS).collect()
}

/// A number in digits of twelve columns by ten lines.
fn large(number: usize) -> Vec<String> {
    let digits: Vec<usize> = number
        .to_string()
        .bytes()
        .map(|digit| usize::from(digit - b'0'))
        .collect();
    (0..10)
        .map(|line| {
            digits
                .iter()
                .map(|&digit| {
                    DIGITS[digit][line / 2]
                        .chars()
                        .flat_map(|dot| [dot; 4])
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("  ")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_number_has_its_digits_side_by_side() {
        let lines = large(17);
        assert_eq!(lines.len(), 10);
        assert_eq!(lines[0], "    ████      ████████████");
        assert_eq!(lines[9], "████████████          ████");
    }

    #[test]
    fn a_line_of_the_log_is_said_without_its_time_and_fits() {
        let line = "9:M 28 Dec 2026 22:05:09.123 # ==> db.c:182 'dictFind(db->dict, key->ptr) == NULL' is not true";
        assert!(what(line).starts_with("==> db.c:182"));
        assert_eq!(what(line).chars().count(), COLUMNS);
    }
}
