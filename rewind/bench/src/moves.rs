//! A machine that was put back is moved to another worker, and looked over
//! there. It needs a cluster of two workers or more.

use std::time::Instant;

use anyhow::{Context as _, Result, bail, ensure};
use virtax::{Arrival, Conflict, Error, MachineHandle};

use crate::bed::{Bed, ran};
use crate::count::Times;

/// Files in memory and on the disk, and what both hold together.
const WRITES: &str = "head -c 16777216 /dev/urandom >/root/blob; \
                      head -c 4194304 /dev/urandom >/run/blob; sync";
const SINCE: &str = "head -c 16777216 /dev/urandom >/root/blob; \
                     head -c 4194304 /dev/urandom >/run/blob; \
                     echo since >/run/since; echo since >/root/since; sync";
const SEES: &str = "cat /proc/sys/kernel/random/boot_id /run/state /root/state; \
                    echo 3 >/proc/sys/vm/drop_caches; \
                    sha256sum /root/blob /run/blob; ls /root /run | grep -v ^count";

pub async fn moves(bed: &Bed, rounds: usize) -> Result<serde_json::Value> {
    let machine = bed.client.machine(&bed.machine);
    let mut workers = std::collections::BTreeSet::new();
    let (mut whole, mut back_there, mut refused, mut named) = (0, 0, 0, 0);
    let (mut to_earlier, mut took, mut brought) = (0, Times::new(), Times::new());
    for round in 0..rounds {
        ran(
            &machine,
            &format!("echo {round} >/run/state; echo {round} >/root/state; {WRITES}"),
        )
        .await?;
        // Read first: the kernel makes its boot id when it's first asked for.
        let then = ran(&machine, SEES).await?;
        let point = machine.capture().name("rewind-bench").wait().await?.id;
        ran(&machine, SINCE).await?;
        // Every other round it is put back by way of a second point, so that
        // its memory and disks went to other layers, not only to empty ones.
        let second = match round % 2 {
            0 => None,
            _ => {
                let then = ran(&machine, SEES).await?;
                let point = machine.capture().name("rewind-bench").wait().await?.id;
                Some((point, then))
            }
        };
        if second.is_some() {
            ran(&machine, WRITES).await?;
            machine.rewind().to(&point).await?;
            to_earlier += 1;
        } else {
            machine.rewind().await?;
        }
        let now = ran(&machine, SEES).await?;
        ensure!(
            now == then,
            "round {round}: put back it has\n{now}and had\n{then}"
        );
        let count = counted(&machine).await?;

        let from = machine.get().await?.on.context("it is on no worker")?;
        let began = Instant::now();
        let now = match machine.move_().wait().await? {
            Arrival::Arrived(now) => now,
            other => bail!("round {round}: the move ended otherwise: {other:?}"),
        };
        let span = began.elapsed();
        took.took(span);
        let on = now.on.context("it is on no worker")?;
        ensure!(on != from, "round {round}: it is still on {from}");
        workers.extend([from.to_string(), on.to_string()]);
        let there = ran(&machine, SEES).await?;
        ensure!(
            there == then,
            "round {round}: on {on} it has\n{there}and had\n{then}"
        );
        ensure!(
            counted(&machine).await? >= count,
            "round {round}: its process began again"
        );
        whole += 1;

        // It has no point of its own here, so a rewind to none named is
        // refused, and it runs on.
        match machine.rewind().await {
            Err(Error::Conflict(Conflict::CannotRewind { .. })) => refused += 1,
            other => bail!("round {round}: put back to a latest point it has not: {other:?}"),
        }
        ensure!(
            ran(&machine, SEES).await? == then,
            "round {round}: refused, and not as it was"
        );
        // Named, it goes to the points taken where it was. The second one's
        // memory it didn't stand on when it moved, so it has to come after it.
        if let Some((second, then)) = &second {
            let began = Instant::now();
            machine.rewind().to(second).await?;
            brought.took(began.elapsed());
            let now = ran(&machine, SEES).await?;
            ensure!(
                now == *then,
                "round {round}: gone on {on} to a point of {from} it left it has\n{now}and had\n{then}"
            );
        }
        ran(&machine, SINCE).await?;
        machine.rewind().to(&point).await?;
        named += 1;
        let now = ran(&machine, SEES).await?;
        ensure!(
            now == then,
            "round {round}: put back on {on} to a point of {from} it has\n{now}and had\n{then}"
        );

        // With a point of its own there it goes back again.
        let here = machine.capture().name("rewind-bench").wait().await?.id;
        ran(&machine, SINCE).await?;
        machine.rewind().await?;
        ensure!(
            ran(&machine, SEES).await? == then,
            "round {round}: not put back on {on}"
        );
        back_there += 1;
        let second = second.map(|(point, _)| point);
        for point in [Some(point), second, Some(here)].into_iter().flatten() {
            bed.client.point(&point).remove().await?;
        }
        eprintln!("{round}: {from} to {on} in {:?}", span);
    }
    Ok(serde_json::json!({
        "rounds": rounds,
        "workers": workers,
        "moved_after_a_rewind_and_whole": whole,
        "of_them_put_back_to_an_earlier_point": to_earlier,
        "refused_without_a_point_named": refused,
        "put_back_to_the_point_it_moved_from": named,
        "gone_to_a_point_left_on_the_other_worker": brought.len(),
        "put_back_again_where_it_went": back_there,
        "move_ms": took.said(),
        "going_to_a_point_left_on_the_other_worker_ms": brought.said(),
    }))
}

async fn counted(machine: &MachineHandle) -> Result<u64> {
    Ok(ran(machine, "cat /run/count").await?.trim().parse()?)
}
