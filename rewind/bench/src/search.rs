//! A search through the states of a loaded server: each step begins from a
//! state found earlier, changes it and keeps what came of it as a point. One
//! machine that goes from state to state, or a new machine for each step.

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

/// Takes a step and says what the server lists after it.
async fn step(machine: &MachineHandle, name: usize) -> Result<String> {
    let line = format!("redis-cli rpush path {name} >/dev/null && redis-cli lrange path 0 -1");
    ran(machine, &line).await
}

async fn kept(machine: &MachineHandle) -> Result<PointId> {
    Ok(machine.capture().name("rewind-bench").wait().await?.id)
}

/// `steps` steps, each from a state drawn by the seed. The bed's machine
/// holds the loaded server.
pub async fn search(
    bed: &Bed,
    steps: usize,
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
    let mut draw = Draw::new(seed);
    let (mut reached, mut captures, mut whole) = (Times::new(), Times::new(), Times::new());
    let begun = Instant::now();
    for name in 1..=steps {
        let open: Vec<usize> = (0..states.len())
            .filter(|at| states[*at].begun < FROM_EACH)
            .collect();
        let from = open[(draw.next() % open.len() as u64) as usize];
        let at = Instant::now();
        let on = match reset {
            Reset::Rewind => {
                machine.rewind().to(&states[from].point).await?;
                machine.clone()
            }
            Reset::Fresh => bed.fresh(&states[from].point).await?,
        };
        let path = step(&on, name).await?;
        reached.took(at.elapsed());
        let taken = Instant::now();
        let point = kept(&on).await?;
        captures.took(taken.elapsed());
        if matches!(reset, Reset::Fresh) {
            bed::gone(&on).await?;
        }
        whole.took(at.elapsed());
        let right = format!("{}{name}\n", states[from].path);
        ensure!(
            path == right,
            "step {name} is at {path:?}, not at {right:?}"
        );
        states[from].begun += 1;
        states.push(State {
            point,
            path,
            begun: 0,
        });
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
    for state in &states {
        bed.client.point(&state.point).remove().await?;
    }
    Ok(serde_json::json!({
        "root": bed::Root::asked()?.said(),
        "steps": steps,
        "seed": seed,
        "keys": keys,
        "seconds": (seconds * 10.0).round() / 10.0,
        "steps_per_second": (steps as f64 / seconds * 100.0).round() / 100.0,
        "until_the_step_is_done_ms": reached.said(),
        "capture_ms": captures.said(),
        "whole_step_ms": whole.said(),
        "states_looked_at_again_and_the_same": same,
    }))
}
