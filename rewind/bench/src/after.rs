//! What a machine that was put back can still do: go on with a connection
//! that was open at its point, take a point that another machine starts
//! from, hibernate and wake, and be put back again after all of that.

use anyhow::{Context as _, Result, ensure};

use crate::bed::{self, Bed, ran};

/// Answers each line it is sent on port 7 with that line.
const ECHOES: &str = "nc -lk -p 7 -e cat & ";

pub async fn after(rounds: usize) -> Result<serde_json::Value> {
    let up = "until [ -s /run/count ]; do sleep 0.01; done";
    let bed = Bed::make(bed::IMAGE, &format!("{ECHOES}{}", bed::COUNTS), up).await?;
    let machine = bed.client.machine(&bed.machine);
    let address = bed.address().await?;
    let address = address.split('/').next().unwrap_or_default();
    // One connection, held open by a process of the other machine.
    let holds = format!(
        "mkfifo /run/in; sleep 1000000 >/run/in & nc {address} 7 </run/in >/run/got; \
         echo ended >/run/ended; sleep 1000000"
    );
    let peer = bed
        .beside("rewind-bench-peer", &holds, bed::small())
        .await?;
    let says = async |word: &str| -> Result<()> {
        ran(&peer, &format!("echo {word} >/run/in")).await?;
        bed::until(&peer, &format!("grep -qx {word} /run/got")).await?;
        ran(&peer, "test ! -e /run/ended").await?;
        Ok(())
    };
    says("before").await.context("the connection never was")?;
    ran(&machine, "echo then >/run/state; echo then >/root/state").await?;
    let state = "cat /run/state /root/state";
    let mut point = machine.capture().name("rewind-bench").wait().await?.id;

    let (mut rewinds, mut words, mut forks, mut wakes) = (0, 0, 0, 0);
    for round in 0..rounds {
        for _ in 0..5 {
            ran(&machine, "echo since >/run/state; echo since >/root/state").await?;
            machine.rewind().await?;
            rewinds += 1;
        }
        // Quiet since the point, however often the machine was put back: a
        // word said on it and then undone would leave its two ends apart.
        says(&format!("word-{round}"))
            .await
            .context("the connection open at the point is gone")?;
        words += 1;
        ensure!(
            ran(&machine, state).await? == "then\nthen\n",
            "not put back"
        );

        // A point of it once it was put back, and a machine from that.
        let next = machine.capture().name("rewind-bench").wait().await?.id;
        let fork = bed.fresh(&next).await?;
        let forked = ran(&fork, state).await?;
        ran(
            &fork,
            "a=$(cat /run/count); sleep 0.1; [ $(cat /run/count) -gt $a ]",
        )
        .await
        .context("the fork's process stands still")?;
        bed::gone(&fork).await?;
        ensure!(forked == "then\nthen\n", "the fork is not as it was");
        forks += 1;
        bed.client.point(&point).remove().await?;
        point = next;

        ran(&machine, "echo since >/run/state").await?;
        machine.rewind().await?;
        let count: u64 = ran(&machine, "cat /run/count").await?.trim().parse()?;
        machine.hibernate().wait().await?;
        machine.wake().wait().await?;
        let woken: u64 = ran(&machine, "cat /run/count").await?.trim().parse()?;
        ensure!(woken >= count, "it woke with less than it had");
        ensure!(
            ran(&machine, state).await? == "then\nthen\n",
            "it woke otherwise"
        );
        wakes += 1;
        // A point is of the vmm it was taken of: the woken machine needs its
        // own.
        let next = machine.capture().name("rewind-bench").wait().await?.id;
        bed.client.point(&point).remove().await?;
        point = next;
        eprintln!("round {} done", round + 1);
    }
    bed.client.point(&point).remove().await?;
    bed::gone(&peer).await?;
    bed.remove().await?;
    Ok(serde_json::json!({
        "rounds": rounds,
        "rewinds_with_the_connection_open": rewinds,
        "answers_on_one_connection_open_at_the_point": words,
        "forks_of_a_machine_put_back": forks,
        "hibernated_and_woken_after_a_rewind": wakes,
    }))
}
