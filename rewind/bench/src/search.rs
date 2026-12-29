//! A search through the states of a loaded server: each step takes a state
//! found earlier, tries some changes from it, and keeps the one that scores
//! best as a point. One machine that goes from state to state, or a new
//! machine for each try. The scores are drawn, the same ones both ways.

use std::time::Instant;

use anyhow::{Result, ensure};
use virtax::{MachineHandle, PointId};

use crate::Reset;
use crate::bed::{self, Bed, ran};
use crate::count::Times;
use crate::redis::Draw;

/// How many steps begin from one state.
const FROM_EACH: usize = 3;

struct State {
    point: PointId,
    /// The steps that led here, as the server lists them.
    path: String,
    begun: usize,
}

/// Makes a change and says what the server lists after it.
async fn tried(machine: &MachineHandle, name: &str) -> Result<String> {
    let line = format!("redis-cli rpush path {name} >/dev/null && redis-cli lrange path 0 -1");
    ran(machine, &line).await
}

/// A point of the machine as it is, not saved yet: it runs on meanwhile.
async fn kept(machine: &MachineHandle) -> Result<PointId> {
    Ok(machine.capture().name("rewind-bench").await?.id)
}

/// Neither way waits for a point to be saved but where a try begins from it.
/// A new machine is removed beside the tries after it, once its point is saved.
///
/// `steps` steps, each from a state drawn by the seed. The bed's machine
/// holds the loaded server.
pub async fn search(
    bed: &Bed,
    (steps, tries): (usize, usize),
    reset: Reset,
    keys: usize,
    seed: u64,
) -> Result<serde_json::Value> {
    let machine = bed.client.machine(&bed.machine);
    let has: usize = crate::hunt::loaded(&machine, keys).await?.parse()?;
    let mut states = vec![State {
        point: kept(&machine).await?,
        path: String::new(),
        begun: 0,
    }];
    bed.client.point(&states[0].point).ready().await?;
    let mut draw = Draw::new(seed);
    let mut going = tokio::task::JoinSet::new();
    let (mut reached, mut captures) = (Times::new(), Times::new());
    // Points of what scored best for a while.
    let mut passed = Vec::new();
    let begun = Instant::now();
    for step in 1..=steps {
        let open: Vec<usize> = (0..states.len())
            .filter(|at| states[*at].begun < FROM_EACH)
            .collect();
        let from = open[(draw.next() % open.len() as u64) as usize];
        let mut best: Option<(u64, State)> = None;
        for of_step in 0..tries {
            let name = format!("{step}.{of_step}");
            let at = Instant::now();
            bed.client.point(&states[from].point).ready().await?;
            let on = match reset {
                Reset::Rewind => {
                    machine.rewind().to(&states[from].point).await?;
                    machine.clone()
                }
                Reset::Fresh => bed.fresh(&states[from].point).await?,
            };
            let path = tried(&on, &name).await?;
            reached.took(at.elapsed());
            let right = format!("{}{name}\n", states[from].path);
            ensure!(path == right, "{name} is at {path:?}, not at {right:?}");
            let score = draw.next();
            let mut point = None;
            if best.as_ref().is_none_or(|(most, _)| score > *most) {
                let taken = Instant::now();
                let kept = kept(&on).await?;
                captures.took(taken.elapsed());
                point = Some(kept.clone());
                let state = State {
                    point: kept,
                    path,
                    begun: 0,
                };
                passed.extend(best.replace((score, state)).map(|(_, state)| state.point));
            }
            if matches!(reset, Reset::Fresh) {
                let client = bed.client.clone();
                going.spawn(async move {
                    if let Some(point) = point {
                        client.point(&point).ready().await?;
                    }
                    bed::gone(&on).await
                });
            }
        }
        states[from].begun += 1;
        states.extend(best.map(|(_, state)| state));
    }
    while let Some(gone) = going.join_next().await {
        gone??;
    }
    for state in &states {
        bed.client.point(&state.point).ready().await?;
    }
    let seconds = begun.elapsed().as_secs_f64();
    // Each state is still what it was when it was kept.
    let mut same = 0;
    for state in &states {
        let on = match reset {
            Reset::Rewind => {
                machine.rewind().to(&state.point).await?;
                machine.clone()
            }
            Reset::Fresh => bed.fresh(&state.point).await?,
        };
        let found = ran(&on, "redis-cli lrange path 0 -1; redis-cli dbsize").await?;
        // An empty list is said as an empty line; any other is one key more.
        let right = if state.path.is_empty() {
            format!("\n{has}\n")
        } else {
            format!("{}{}\n", state.path, has + 1)
        };
        ensure!(found == right, "a state is {found:?}, not {right:?}");
        same += 1;
        if matches!(reset, Reset::Fresh) {
            bed::gone(&on).await?;
        }
    }
    for point in passed.iter().chain(states.iter().map(|state| &state.point)) {
        bed.client.point(point).ready().await?;
        bed.client.point(point).remove().await?;
    }
    Ok(serde_json::json!({
        "root": bed::Root::asked()?.said(),
        "steps": steps,
        "tries_of_each_step": tries,
        "seed": seed,
        "keys": keys,
        "seconds": (seconds * 10.0).round() / 10.0,
        "tries_per_second": ((steps * tries) as f64 / seconds * 100.0).round() / 100.0,
        "until_a_try_is_done_ms": reached.said(),
        "until_a_capture_answers_ms": captures.said(),
        "states_looked_at_again_and_the_same": same,
    }))
}
