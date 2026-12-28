//! One machine put back many times over, each time checked from inside.

use anyhow::{Context as _, Result, ensure};
use std::time::Instant;
use virtax::{MachineHandle, PointId};

use crate::bed::{self, Bed, ran};
use crate::count::Times;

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

pub struct Said {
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

/// A machine at its latest point, and how it was then.
pub struct Checked {
    machine: MachineHandle,
    point: PointId,
    then: Said,
    hostname: String,
    leaves: String,
    pub calls: Times,
    pub held: Times,
    pub first: Times,
    pub pages: Vec<u64>,
}

impl Checked {
    /// Takes a point of the machine; before each rewind to it the machine
    /// writes this many MiB of memory, and what else a round leaves.
    pub async fn new(bed: &Bed, writes: usize) -> Result<Self> {
        let machine = bed.client.machine(&bed.machine);
        let hostname = ran(&machine, "cat /etc/hostname").await?;
        // The kernel draws its boot's id when it is first read: before the
        // point.
        ran(&machine, SAYS).await?;
        let point = machine.capture().name("rewind-bench").wait().await?.id;
        let then = read(&ran(&machine, SAYS).await?)?;
        Ok(Self {
            machine,
            point,
            then,
            hostname,
            leaves: leaves(writes),
            calls: Times::new(),
            held: Times::new(),
            first: Times::new(),
            pages: Vec::new(),
        })
    }

    /// Another point, in the place of the one before.
    pub async fn again(&mut self, bed: &Bed) -> Result<()> {
        let before = self.point.clone();
        self.point = self.machine.capture().name("rewind-bench").wait().await?.id;
        self.then = read(&ran(&self.machine, SAYS).await?)?;
        bed.client.point(&before).remove().await?;
        Ok(())
    }

    /// The machine writes, is put back, and must have none of it.
    pub async fn round(&mut self) -> Result<()> {
        let machine = &self.machine;
        let left = ran(machine, &self.leaves).await?;
        ensure!(left.trim() == "left", "nothing was left: {left}");
        let left = read(&ran(machine, SAYS).await?)?.rest;
        ensure!(left == LEFT, "the check does not see what was left: {left}");
        let from = Instant::now();
        let rewound = machine.rewind().await?;
        self.calls.took(from.elapsed());
        let now = ran(machine, SAYS).await?;
        self.first.took(from.elapsed());
        self.held.took(rewound.held_still);
        self.pages.push(rewound.pages);
        ensure!(rewound.point == self.point, "it went to another point");
        let now = read(&now)?;
        ensure!(now.boot == self.then.boot, "the machine booted again");
        ensure!(
            now.rest == NONE_LEFT,
            "something of the round is still there: {}",
            now.rest
        );
        // The clock process goes on from its count at the point: were its
        // memory not put back, it would be further each round.
        ensure!(
            now.count <= self.then.count + 100,
            "the process counts on from {}, not {}",
            now.count,
            self.then.count
        );
        ensure!(
            ran(machine, "cat /etc/hostname").await? == self.hostname,
            "a file of the image is not what it was"
        );
        Ok(())
    }

    /// Removes its point; what was measured until then.
    pub async fn said(mut self, bed: &Bed) -> Result<serde_json::Value> {
        bed.client.point(&self.point).remove().await?;
        self.pages.sort_unstable();
        Ok(serde_json::json!({
            "pages_median": self.pages.get(self.pages.len() / 2),
            "held_still_ms": self.held.said(),
            "call_ms": self.calls.said(),
            "until_first_exec_ms": self.first.said(),
        }))
    }
}

pub async fn clean(bed: &Bed, rounds: usize, writes: usize) -> Result<serde_json::Value> {
    let mut checked = Checked::new(bed, writes).await?;
    let vmm = bed::process(&bed.machine);
    for round in 1..=rounds {
        checked
            .round()
            .await
            .with_context(|| format!("round {round}"))?;
        if round % 100 == 0 {
            eprintln!("{round} of {rounds} clean");
        }
    }
    ensure!(
        vmm == bed::process(&bed.machine),
        "the machine changed its process"
    );
    let mut said = checked.said(bed).await?;
    said["rounds"] = rounds.into();
    said["clean"] = rounds.into();
    said["written_mib"] = writes.into();
    said["vmm_process"] = vmm
        .map_or("not seen from here", |_| "the same throughout")
        .into();
    Ok(said)
}
