//! Resets per second in two ways, by turns, with the same work after each.

use std::time::{Duration, Instant};

use anyhow::Result;
use futures_util::future::try_join_all;
use virtax::{MachineHandle, PointId};

use crate::bed::{self, Bed, ran};
use crate::count::Times;

/// How long one way goes on before it is the other's turn: what else the host
/// does then falls on both.
const TURN: Duration = Duration::from_secs(2);

pub struct Asked {
    /// How long each way is gone about, its turns together.
    pub span: Duration,
    pub writes: usize,
    pub at_once: usize,
    pub rewinds: bool,
}

/// One way's resets.
#[derive(Default)]
struct Way {
    spent: Duration,
    /// From the ask until it was answered, and until the work was done too.
    reset: Times,
    worked: Times,
    /// And until the machine was gone, of a machine made for one use.
    gone: Times,
}

impl Way {
    fn said(&self, at_once: usize) -> serde_json::Value {
        let mut said = serde_json::json!({
            "per_second": self.worked.len() as f64 / self.spent.as_secs_f64(),
            "reset_ms": self.reset.said(),
            "reset_and_work_ms": self.worked.said(),
        });
        if self.gone.len() > 0 {
            said["reset_work_and_removal_ms"] = self.gone.said();
            // What a removal that took no time at all would leave.
            said["per_second_were_removal_free"] =
                (at_once as f64 * self.worked.per_second()).into();
        }
        said
    }

    fn add(&mut self, more: Self) {
        self.reset.add(more.reset);
        self.worked.add(more.worked);
        self.gone.add(more.gone);
    }
}

pub async fn rates(bed: &Bed, asked: &Asked) -> Result<serde_json::Value> {
    let first = bed.client.machine(&bed.machine);
    let point = first.capture().name("rewind-bench").wait().await?.id;
    let line = format!(
        "dd if=/dev/zero of=/run/worked bs=1M count={} 2>/dev/null",
        asked.writes
    );
    // Each rewound machine has a latest point of its own.
    let mut machines = vec![first];
    let mut points = vec![point.clone()];
    if asked.rewinds {
        for _ in 1..asked.at_once {
            let machine = bed.fresh(&point).await?;
            points.push(machine.capture().name("rewind-bench").wait().await?.id);
            machines.push(machine);
        }
    }
    let measured = by_turns(bed, asked, &machines, &point, &line).await;
    for machine in &machines[1..] {
        bed::gone(machine).await?;
    }
    for point in &points {
        bed.client.point(point).remove().await?;
    }
    measured
}

async fn by_turns(
    bed: &Bed,
    asked: &Asked,
    machines: &[MachineHandle],
    point: &PointId,
    line: &str,
) -> Result<serde_json::Value> {
    let (mut starts, mut rewinds) = (Way::default(), Way::default());
    while starts.spent < asked.span {
        // One way's machines stand still during the other's turn.
        if asked.rewinds {
            try_join_all(machines.iter().map(|machine| machine.pause().wait())).await?;
        }
        let begun = Instant::now();
        let made = (0..asked.at_once).map(|_| starting(bed, point, line, begun));
        for way in try_join_all(made).await? {
            starts.add(way);
        }
        starts.spent += begun.elapsed();
        if asked.rewinds {
            try_join_all(machines.iter().map(|machine| machine.resume().wait())).await?;
            let begun = Instant::now();
            let put_back = machines
                .iter()
                .map(|machine| rewinding(machine, line, begun));
            for way in try_join_all(put_back).await? {
                rewinds.add(way);
            }
            rewinds.spent += begun.elapsed();
        }
    }
    let mut measured = serde_json::json!({
        "at_once": asked.at_once,
        "work": { "writes_mib": asked.writes },
        "seconds_each": asked.span.as_secs(),
        "start_from_a_point": starts.said(asked.at_once),
    });
    if asked.rewinds {
        measured["rewind"] = rewinds.said(asked.at_once);
    }
    Ok(measured)
}

/// Machines made from the point, each used once and removed, for a turn.
async fn starting(bed: &Bed, point: &PointId, line: &str, from: Instant) -> Result<Way> {
    let mut way = Way::default();
    while from.elapsed() < TURN {
        let begun = Instant::now();
        let machine = bed.fresh(point).await?;
        way.reset.took(begun.elapsed());
        ran(&machine, line).await?;
        way.worked.took(begun.elapsed());
        bed::gone(&machine).await?;
        way.gone.took(begun.elapsed());
    }
    Ok(way)
}

/// One machine put back over and over, for a turn.
async fn rewinding(machine: &MachineHandle, line: &str, from: Instant) -> Result<Way> {
    let mut way = Way::default();
    while from.elapsed() < TURN {
        let begun = Instant::now();
        machine.rewind().await?;
        way.reset.took(begun.elapsed());
        ran(machine, line).await?;
        way.worked.took(begun.elapsed());
    }
    Ok(way)
}
