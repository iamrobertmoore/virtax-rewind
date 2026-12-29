//! One machine put back many times over, each time checked from inside.

use anyhow::{Context as _, Result, ensure};
use std::time::Instant;
use virtax::{MachineHandle, PointId};

use crate::bed::{self, Bed, ran};
use crate::count::Times;

/// How long the clock process waits between two counts.
const COUNTS_EVERY_MS: u128 = 10;

/// What is in memory at the point, for each round to write over in part.
const KNOWN: &str = "dd if=/dev/urandom of=/run/known bs=64k count=64 2>/dev/null";

/// What the machine says of itself: its boot, its clock process's count, a
/// sum of the 4 MiB known, and whether anything of a round is there.
const SAYS: &str = "cat /proc/sys/kernel/random/boot_id /run/count; sha256sum </run/known; \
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
         for at in 3 200 511 800 1023; do \
         dd if=/dev/urandom of=/run/known bs=4k seek=$at count=1 conv=notrunc 2>/dev/null; done; \
         sh -c 'sleep 1000; : of-a-round-process' >/dev/null 2>&1 </dev/null & \
         test -s /run/of-a-round && echo left"
    )
}

pub struct Said {
    boot: String,
    count: u64,
    known: String,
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
    let known = lines.next().context("no sum")?.to_owned();
    Ok(Said {
        boot,
        count,
        known,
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
    /// How many rewinds went to this point, and the calls of those that gave
    /// up every page the machine had kept, beside all the others.
    to_this: usize,
    dropping: Times,
}

/// One rewind to the same point in this many gives up every page the machine
/// had kept instead of copying them over: `SHEDS_EVERY` in the worker.
const DROPS_EVERY: usize = 256;

impl Checked {
    /// Takes a point of the machine; before each rewind to it the machine
    /// writes this many MiB of memory, and what else a round leaves.
    pub async fn new(bed: &Bed, writes: usize) -> Result<Self> {
        let machine = bed.client.machine(&bed.machine);
        let hostname = ran(&machine, "cat /etc/hostname").await?;
        // The kernel draws its boot's id when it is first read: before the
        // point.
        ran(&machine, KNOWN).await?;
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
            to_this: 0,
            dropping: Times::new(),
        })
    }

    /// Another point, in the place of the one before.
    pub async fn again(&mut self, bed: &Bed) -> Result<()> {
        let before = self.point.clone();
        self.point = self.machine.capture().name("rewind-bench").wait().await?.id;
        self.then = read(&ran(&self.machine, SAYS).await?)?;
        bed.client.point(&before).remove().await?;
        self.to_this = 0;
        Ok(())
    }

    /// The machine writes, is put back, and must have none of it.
    pub async fn round(&mut self) -> Result<()> {
        let machine = &self.machine;
        let left = ran(machine, &self.leaves).await?;
        ensure!(left.trim() == "left", "nothing was left: {left}");
        let left = read(&ran(machine, SAYS).await?)?;
        ensure!(
            left.rest == LEFT && left.known != self.then.known,
            "the check does not see what was left: {}",
            left.rest
        );
        let from = Instant::now();
        let rewound = machine.rewind().await?;
        self.calls.took(from.elapsed());
        self.to_this += 1;
        if self.to_this.is_multiple_of(DROPS_EVERY) {
            self.dropping.took(from.elapsed());
        }
        let now = ran(machine, SAYS).await?;
        let since = from.elapsed();
        self.first.took(since);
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
        ensure!(
            now.known == self.then.known,
            "4 MiB of its memory are not what they were"
        );
        // The clock process goes on from its count at the point, and by no
        // more than there was time for since.
        let most = self.then.count + (since.as_millis() / COUNTS_EVERY_MS) as u64 + 1;
        ensure!(
            now.count <= most,
            "the process counts {}, and at most {most} since its point",
            now.count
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
            "until_the_machine_said_what_it_has_ms": self.first.said(),
            "call_of_one_in_256_that_drops_every_page_ms": self.dropping.said(),
        }))
    }
}

/// Rounds, and those of them that were found clean. One that was not is said
/// with why, and the next goes on.
#[derive(Default)]
pub struct Counted {
    pub rounds: usize,
    pub clean: usize,
    pub why: Vec<String>,
}

impl Counted {
    pub fn add(&mut self, round: Result<()>) {
        self.rounds += 1;
        match round {
            Ok(()) => self.clean += 1,
            Err(error) => {
                eprintln!("round {}: {error:#}", self.rounds);
                self.why.push(format!("round {}: {error:#}", self.rounds));
            }
        }
    }
}

pub async fn clean(bed: &Bed, rounds: usize, writes: usize) -> Result<serde_json::Value> {
    let mut checked = Checked::new(bed, writes).await?;
    let vmm = bed::process(&bed.machine);
    let mut counted = Counted::default();
    for round in 1..=rounds {
        counted.add(checked.round().await);
        if round % 100 == 0 {
            eprintln!("{} of {round} clean", counted.clean);
        }
    }
    ensure!(
        vmm == bed::process(&bed.machine),
        "the machine changed its process"
    );
    let mut said = checked.said(bed).await?;
    said["rounds"] = counted.rounds.into();
    said["clean"] = counted.clean.into();
    said["not_clean"] = counted.why.into();
    said["written_mib"] = writes.into();
    said["vmm_process"] = vmm
        .map_or("not seen from here", |_| "the same throughout")
        .into();
    Ok(said)
}
