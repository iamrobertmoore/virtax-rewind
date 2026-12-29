//! How long it takes a machine to go from one branch to another: two points
//! with the same one below them, by the pages of memory and by the disk that
//! each wrote since, beside a new machine made from the same point.

use std::time::Instant;

use anyhow::{Result, ensure};
use virtax::{Block, MachineHandle, PointId};

use crate::bed::{self, Bed, ran};
use crate::count::Times;
use crate::disk;

/// Pages of memory and MiB of disk that each branch wrote.
const WROTE: [(u64, u64); 8] = [
    (0, 0),
    (1_000, 0),
    (10_000, 0),
    (50_000, 0),
    (0, 1),
    (0, 16),
    (0, 64),
    (0, 256),
];

async fn branch(
    machine: &MachineHandle,
    base: &PointId,
    name: &str,
    (pages, mib): (u64, u64),
) -> Result<PointId> {
    machine.rewind().to(base).await?;
    let line = format!(
        "echo {name} >/run/branch; dd if=/dev/urandom of=/run/written bs=4k count={pages} 2>/dev/null; \
         dd if=/dev/urandom of=/data/written bs=1M count={mib} oflag=direct 2>/dev/null; echo {name} >/data/branch; sync"
    );
    ran(machine, &line).await?;
    Ok(machine.capture().name("rewind-bench").wait().await?.id)
}

pub async fn branches(bed: &Bed, rounds: usize, most_mib: u64) -> Result<serde_json::Value> {
    let machine = bed.client.machine(&bed.machine);
    let data = bed.client.disks().from_image(bed::IMAGE).wait().await?;
    machine
        .plug(Block::new("data", &data.id).mount_at("/data"))
        .await?;
    bed::until(&machine, "grep -q ' /data ' /proc/mounts").await?;
    let base = machine.capture().name("rewind-bench").wait().await?.id;
    let mut said = Vec::new();
    for wrote in WROTE.into_iter().filter(|(_, mib)| *mib <= most_mib) {
        let ends = [
            ("one", branch(&machine, &base, "one", wrote).await?),
            ("two", branch(&machine, &base, "two", wrote).await?),
        ];
        let (mut calls, mut held, mut first) = (Times::new(), Times::new(), Times::new());
        let mut pages = Vec::new();
        // The machine is at the second one, so each round goes across.
        for round in 0..rounds {
            let (name, to) = &ends[round % 2];
            let begun = Instant::now();
            let rewound = machine.rewind().to(to).await?;
            calls.took(begun.elapsed());
            let found = ran(&machine, "cat /run/branch /data/branch").await?;
            first.took(begun.elapsed());
            ensure!(found == format!("{name}\n{name}\n"), "it is at {found:?}");
            held.took(rewound.held_still);
            pages.push(rewound.pages);
        }
        // Back to where it is now, on the layers it has.
        let (mut again, mut again_first) = (Times::new(), Times::new());
        for _ in 0..rounds {
            let begun = Instant::now();
            machine.rewind().await?;
            again.took(begun.elapsed());
            ran(&machine, "cat /run/branch /data/branch").await?;
            again_first.took(begun.elapsed());
        }
        // What the same takes with a machine made for it.
        let mut fresh = Times::new();
        for round in 0..rounds.div_ceil(4) {
            let (name, from) = &ends[round % 2];
            let begun = Instant::now();
            let made = disk::made_from(bed, from).await?;
            let found = ran(&made, "cat /run/branch /data/branch").await?;
            fresh.took(begun.elapsed());
            bed::gone(&made).await?;
            ensure!(found == format!("{name}\n{name}\n"), "it is at {found:?}");
        }
        pages.sort_unstable();
        eprintln!("{} pages, {} MiB done", wrote.0, wrote.1);
        said.push(serde_json::json!({
            "pages_each": wrote.0,
            "disk_mib_each": wrote.1,
            "pages_changed_median": pages.get(pages.len() / 2),
            "held_still_ms": held.said(),
            "call_ms": calls.said(),
            "until_first_exec_ms": first.said(),
            "to_where_it_is_call_ms": again.said(),
            "to_where_it_is_until_first_exec_ms": again_first.said(),
            "new_machine_until_first_exec_ms": fresh.said(),
        }));
        machine.rewind().to(&base).await?;
        for (_, end) in &ends {
            bed.client.point(end).remove().await?;
        }
    }
    bed.client.point(&base).remove().await?;
    Ok(serde_json::json!({ "rounds": rounds, "by_what_each_branch_wrote": said }))
}
