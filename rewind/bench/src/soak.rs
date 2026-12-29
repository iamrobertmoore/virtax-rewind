//! Checked rewinds for a long time, beside what else a worker does: another
//! machine loads the rewound one's net all the while, a third is captured and
//! forked, and the rewound one takes a new point now and then. What the host
//! module holds is read as it goes, and must be what it was once all is gone.

use anyhow::{Context as _, Result, ensure};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::bed::{self, Bed, ran};
use crate::clean::{Checked, Counted};

/// The rewound machine counts, and serves a file of 1 MiB.
const SERVES: &str = "mkdir -p /run/www; dd if=/dev/urandom of=/run/www/it bs=1M count=1 2>/dev/null; httpd -p 80 -h /run/www; ";
/// A new point of the rewound machine after this many rounds: enough for two
/// of them to be of the kind that gives up every page.
const AGAIN: usize = 600;

struct Forks {
    captures: usize,
    forks: usize,
}

pub async fn soak(span: Duration, look: &Path) -> Result<serde_json::Value> {
    let before = held(look).await?;
    let up = "until [ -s /run/count ]; do sleep 0.01; done";
    let runs = format!("{SERVES}{}", bed::COUNTS);
    let bed = Bed::make(bed::IMAGE, &runs, up).await?;
    let address = bed.address().await?;
    let address = address.split('/').next().unwrap_or_default().to_owned();
    // A transfer a rewind cuts off is no fault: its other end is as it was.
    let loads = format!(
        "ok=0; cut=0; while :; do if wget -q -T 2 -O /dev/null http://{address}/it; \
         then ok=$((ok+1)); else cut=$((cut+1)); fi; echo $ok $cut >/run/loads; done"
    );
    let loader = bed
        .beside("rewind-bench-loader", &loads, bed::small())
        .await?;
    let other = bed
        .beside("rewind-bench-other", bed::COUNTS, bed::small())
        .await?;
    let vmm = bed::process(&bed.machine);

    let until = Instant::now() + span;
    let forked = async {
        let mut done = Forks {
            captures: 0,
            forks: 0,
        };
        while Instant::now() < until {
            let point = other.capture().name("rewind-bench-other").wait().await?;
            done.captures += 1;
            let made = bed.fresh(&point.id).await?;
            ran(&made, "test -s /run/count").await?;
            bed::gone(&made).await?;
            done.forks += 1;
            bed.client.point(&point.id).remove().await?;
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        anyhow::Ok(done)
    };
    let watched = async {
        let mut seen = Vec::new();
        let every = (span / 60).max(Duration::from_secs(1));
        while Instant::now() < until {
            seen.push(held(look).await?);
            tokio::time::sleep(every).await;
        }
        anyhow::Ok(seen)
    };
    let rewound = async {
        let mut checked = Checked::new(&bed, 1).await?;
        let (mut counted, mut points) = (Counted::default(), 1_usize);
        while Instant::now() < until {
            counted.add(checked.round().await);
            if counted.rounds.is_multiple_of(AGAIN) {
                checked.again(&bed).await?;
                points += 1;
                eprintln!("{} of {} clean", counted.clean, counted.rounds);
            }
        }
        anyhow::Ok((counted, points, checked.said(&bed).await?))
    };
    let (forked, seen, (counted, points, times)) = tokio::try_join!(forked, watched, rewound)?;
    ensure!(
        vmm == bed::process(&bed.machine),
        "the machine changed its process"
    );
    let loaded = ran(&loader, "cat /run/loads").await?;
    let mut loaded = loaded
        .split_whitespace()
        .filter_map(|n| n.parse::<u64>().ok());
    let (whole, cut) = (loaded.next(), loaded.next());
    bed::gone(&loader).await?;
    bed::gone(&other).await?;
    bed.remove().await?;
    // The worker lets go of what the machines had a moment after.
    let from = Instant::now();
    let after = loop {
        let after = held(look).await?;
        if after["layers"] == before["layers"] || from.elapsed() > Duration::from_secs(120) {
            break after;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    ensure!(
        after["layers"] == before["layers"] && after["regions"] == before["regions"],
        "the host module holds more than before: {before} then, {after} now"
    );
    Ok(serde_json::json!({
        "seconds": span.as_secs(),
        "rewinds": counted.rounds,
        "clean": counted.clean,
        "not_clean": counted.why,
        "points_of_the_rewound_machine": points,
        "times": times,
        "other_machine": { "captures": forked.captures, "forks": forked.forks },
        "net": { "files_of_1_mib_served": whole, "cut_off_by_a_rewind_or_failed": cut },
        "module_before": before,
        "module_during": seen,
        "module_after": after,
    }))
}

/// What the host module says it holds.
async fn held(look: &Path) -> Result<serde_json::Value> {
    let said = tokio::process::Command::new(look)
        .arg("held")
        .output()
        .await
        .with_context(|| format!("cannot run {}", look.display()))?;
    ensure!(
        said.status.success(),
        "{}",
        String::from_utf8_lossy(&said.stderr)
    );
    Ok(serde_json::from_slice(&said.stdout)?)
}
