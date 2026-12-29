//! Three machines that go to any point of the tree they grow together, their
//! own and each other's, in an order drawn at random: every file of both disks
//! is read back from them each time, with what was in memory, and each machine
//! must have its own address still. Now and then one of them hibernates and
//! wakes after a switch, or a new machine is made from a point it took then.

use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use virtax::{Block, Device, MachineHandle, PointId};

use crate::bed::{self, Bed, ran};
use crate::count::Times;
use crate::disk::{self, changes, differ};

/// What is in memory: a file, and the shell that counts.
const MEMORY: &str = "sha256sum /run/kept; cat /run/mark";

struct Node {
    id: PointId,
    of: usize,
    files: String,
    memory: String,
    /// What the counting process had come to.
    count: u64,
}

struct Walker {
    machine: MachineHandle,
    address: String,
}

async fn count(machine: &MachineHandle) -> Result<u64> {
    Ok(ran(machine, "cat /run/count").await?.trim().parse()?)
}

/// Its files on both disks, as the disks have them, but for the two that say
/// its own name.
async fn files(machine: &MachineHandle) -> Result<String> {
    let seen = disk::seen(machine).await?;
    Ok(disk::but_its_name(&seen.digest))
}

async fn taken(walker: &Walker, of: usize) -> Result<Node> {
    let files = files(&walker.machine).await?;
    let memory = ran(&walker.machine, MEMORY).await?;
    let count = count(&walker.machine).await?;
    let point = walker.machine.capture().name("rewind-bench").wait().await?;
    Ok(Node {
        id: point.id.clone(),
        of,
        files,
        memory,
        count,
    })
}

async fn address(machine: &MachineHandle) -> Result<String> {
    let devices = machine.get().await?.shape.devices;
    let address = devices.iter().find_map(|device| match device {
        Device::Net(net) => net.address.clone(),
        _ => None,
    });
    address.context("the machine has no address")
}

/// Whether the machine is what it was at `node`, and still itself.
async fn looked_over(walker: &Walker, node: &Node, since: Instant) -> Result<()> {
    let machine = &walker.machine;
    let memory = ran(machine, MEMORY).await?;
    ensure!(
        memory == node.memory,
        "memory: then {}, now {memory}",
        node.memory
    );
    // Its process went on from where it was, a hundred times a second at most.
    let now = count(machine).await?;
    let most = node.count + 200 + since.elapsed().as_millis() as u64 / 10;
    ensure!(
        (node.count..most).contains(&now),
        "its process counted {} then and {now} now",
        node.count
    );
    let has = format!(
        "ip -4 addr show dev eth0 | grep -q 'inet {}/' && [ $(ip -4 addr show dev eth0 | grep -c inet) = 1 ]",
        walker.address
    );
    bed::until(machine, &has).await.context("its address")?;
    let files = files(machine).await?;
    ensure!(files == node.files, "{}", differ(&node.files, &files));
    Ok(())
}

pub async fn tree(bed: &Bed, rounds: usize, most: usize) -> Result<serde_json::Value> {
    let first = bed.client.machine(&bed.machine);
    let data = bed.client.disks().from_image(bed::IMAGE).wait().await?;
    first
        .plug(Block::new("data", &data.id).mount_at("/data"))
        .await?;
    bed::until(&first, "grep -q ' /data ' /proc/mounts").await?;
    ran(&first, disk::FILLS).await?;
    ran(
        &first,
        "dd if=/dev/urandom of=/run/kept bs=1M count=8 2>/dev/null; echo first >/run/mark",
    )
    .await?;
    let address_of_first = address(&first).await?;
    let mut walkers = vec![Walker {
        machine: first,
        address: address_of_first,
    }];
    let mut nodes = vec![taken(&walkers[0], 0).await?];
    for _ in 0..2 {
        let machine = disk::made_from(bed, &nodes[0].id).await?;
        let address = address(&machine).await?;
        walkers.push(Walker { machine, address });
    }
    let mut random = 0x9e37_79b9_7f4a_7c15u64;
    let mut draw = |below: usize| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        (random >> 8) as usize % below
    };
    let (mut own, mut others) = (Times::new(), Times::new());
    let (mut whole, mut switches, mut forks, mut wakes) = (0, 0, 0, 0);
    let mut held = Vec::new();
    let mut failed = Vec::new();
    for round in 1..=rounds {
        let which = draw(walkers.len());
        let walker = &walkers[which];
        ran(&walker.machine, &changes(round)).await?;
        ran(
            &walker.machine,
            &format!("dd if=/dev/urandom of=/run/kept bs=1M count={} seek={} conv=notrunc 2>/dev/null; echo {round} >/run/mark", draw(4), draw(8)),
        )
        .await?;
        if nodes.len() < most && draw(3) == 0 {
            nodes.push(taken(walker, which).await?);
            continue;
        }
        let node = &nodes[draw(nodes.len())];
        let begun = Instant::now();
        let rewound = walker.machine.rewind().to(&node.id).await;
        let took = begun.elapsed();
        switches += 1;
        let looked = match rewound {
            Ok(rewound) => {
                held.push(rewound.held_still);
                match node.of == which {
                    true => own.took(took),
                    false => others.took(took),
                }
                looked_over(walker, node, begun).await
            }
            Err(error) => Err(error.into()),
        };
        match looked {
            Ok(()) => whole += 1,
            Err(error) => failed.push(format!(
                "round {round}, machine {which} to {} of machine {}: {error:#}",
                node.id, node.of
            )),
        }
        eprintln!(
            "{round}: machine {which} to a point of machine {}, {:.1} ms: {whole} of {switches} whole{}",
            node.of,
            took.as_secs_f64() * 1e3,
            failed
                .last()
                .map_or(String::new(), |last| format!("; last failure: {last}")),
        );
        ensure!(failed.len() < 5, "it fails over and over: {failed:?}");
        // It hibernates and wakes with what it has, and goes on from there.
        if switches % 10 == 5 {
            ran(&walker.machine, &changes(rounds + round)).await?;
            let had = (
                files(&walker.machine).await?,
                ran(&walker.machine, MEMORY).await?,
            );
            let counted = count(&walker.machine).await?;
            walker.machine.hibernate().wait().await?;
            walker.machine.wake().wait().await?;
            wakes += 1;
            let has = (
                files(&walker.machine).await?,
                ran(&walker.machine, MEMORY).await?,
            );
            if had != has || count(&walker.machine).await? < counted {
                failed.push(format!(
                    "machine {which}, woken after round {round}: {}",
                    differ(&had.0, &has.0)
                ));
            }
        }
        // The pool has of a machine that went elsewhere what the machine has.
        if switches % 20 == 0 {
            let node = taken(walker, which).await?;
            forks += 1;
            let made = disk::made_from(bed, &node.id).await?;
            let same = files(&made).await;
            bed::gone(&made).await?;
            let same = same?;
            if same != node.files {
                failed.push(format!(
                    "the machine made after round {round}: {}",
                    differ(&node.files, &same)
                ));
            }
            // It takes the place of another, whose layers go.
            let at = 1 + draw(nodes.len() - 1);
            let gone = std::mem::replace(&mut nodes[at], node);
            bed.client.point(&gone.id).remove().await?;
        }
    }
    for walker in &walkers[1..] {
        bed::gone(&walker.machine).await?;
    }
    for node in &nodes {
        bed.client.point(&node.id).remove().await?;
    }
    held.sort_unstable();
    let at = |part: usize| held.get(held.len() * part / 100).map(Duration::as_micros);
    Ok(serde_json::json!({
        "root": bed::Root::OnDisk.said(),
        "machines": walkers.len(),
        "points": nodes.len(),
        "switches": switches,
        "whole": whole,
        "failed": failed,
        "machines_made_after": forks,
        "hibernated_and_woken_after": wakes,
        "to_its_own_points_ms": own.said(),
        "to_another_machines_ms": others.said(),
        "held_still_us": { "median": at(50), "p99": at(99) },
    }))
}
