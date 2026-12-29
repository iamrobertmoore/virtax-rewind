//! How long a rewind takes: by the pages the machine wrote since its point,
//! and by how much memory it has, beside a new machine from the same point.

use anyhow::Result;
use std::time::Instant;
use virtax::{Bytes, Size};

use crate::bed::{self, Bed, Root, ran};
use crate::count::Times;

const PAGES: [u64; 7] = [0, 100, 1_000, 5_000, 10_000, 50_000, 100_000];
const GIB: [u64; 5] = [1, 2, 4, 8, 12];
/// What is written before each rewind while the memory's size is what varies.
const WRITTEN: u64 = 1_000;

pub async fn curve(rounds: usize) -> Result<serde_json::Value> {
    let up = "until [ -s /run/count ]; do sleep 0.01; done";
    let mut by_pages = Vec::new();
    let mut by_size = Vec::new();
    for gib in GIB {
        let size = Size::new(2, Bytes::gib(gib));
        let bed = Bed::with(bed::IMAGE, bed::COUNTS, up, Root::asked()?, size).await?;
        let machine = bed.client.machine(&bed.machine);
        // Memory the point holds: 3 of 8 parts of the machine's.
        ran(
            &machine,
            &format!("dd if=/dev/zero of=/run/full bs=1M count={}", gib * 384),
        )
        .await?;
        let point = machine.capture().name("rewind-bench").wait().await?;
        let mut rewinds = by(&bed, WRITTEN, rounds).await?;
        rewinds["gib"] = gib.into();
        let mut fresh = Times::new();
        for _ in 0..rounds {
            let begun = Instant::now();
            let made = bed.fresh(&point.id).await?;
            ran(&made, "true").await?;
            fresh.took(begun.elapsed());
            bed::gone(&made).await?;
        }
        rewinds["start_from_a_point_until_first_exec_ms"] = fresh.said();
        eprintln!("{gib} GiB done");
        by_size.push(rewinds);
        // The pages are written in a machine with room for all of them.
        if gib == 4 {
            for pages in PAGES {
                by_pages.push(by(&bed, pages, rounds).await?);
                eprintln!("{pages} pages done");
            }
        }
        bed.client.point(&point.id).remove().await?;
        bed.remove().await?;
    }
    Ok(serde_json::json!({
        "rounds": rounds,
        "by_pages_written_in_4_gib": by_pages,
        "by_memory_size": by_size,
    }))
}

/// Rewinds of the machine after it wrote this many pages of a file that it
/// keeps in memory.
async fn by(bed: &Bed, pages: u64, rounds: usize) -> Result<serde_json::Value> {
    let machine = bed.client.machine(&bed.machine);
    let writes = format!("dd if=/dev/zero of=/run/written bs=4k count={pages} 2>/dev/null");
    let (mut calls, mut held, mut undone) = (Times::new(), Times::new(), Vec::new());
    let mut first = Times::new();
    for _ in 0..rounds {
        ran(&machine, &writes).await?;
        let begun = Instant::now();
        let rewound = machine.rewind().await?;
        calls.took(begun.elapsed());
        ran(&machine, "true").await?;
        first.took(begun.elapsed());
        held.took(rewound.held_still);
        undone.push(rewound.pages);
    }
    undone.sort_unstable();
    Ok(serde_json::json!({
        "pages_asked": pages,
        "pages_undone_median": undone.get(undone.len() / 2),
        "held_still_ms": held.said(),
        "call_ms": calls.said(),
        "until_first_exec_ms": first.said(),
    }))
}
