//! A machine put back to its latest point where it runs: the same vmm, tap
//! and addresses, with the memory, processors and devices it had then. The
//! host module undoes only the pages the machine wrote since, which are all
//! in its regions' own layers for as long as those are the ones its point's
//! freeze put on top; anything that froze it since (another point, a move or
//! a hibernation cut short) put others there, and it is refused.
//!
//! Its disks are not put back: a machine one of whose disks was written since
//! is refused, and runs on as it was.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use virtax_vmm as vmm;

use super::{Cluster, Hand, HeldRegion, Moment, Processes, Steer, alter, lock, moment_told, runs};
use crate::names::*;
use crate::peers::{NotRewound, Rewound};
use crate::state::{Disk, Kept, Machine, Phase, Saved, State, Taken};

type Storage = virtax_storage::storage_client::StorageClient<tonic::transport::Channel>;

/// The pages a machine writes again after each rewind are copied over and
/// kept, so that it writes them without a fault; those it wrote once and
/// never again are kept too. One rewind in this many gives all of them up.
const SHEDS_EVERY: u32 = 256;

/// How long the storage server is given to say whether the machine's disks
/// were written.
const STORAGE_ANSWERS: Duration = Duration::from_secs(5);

/// The point taken last of a machine that still runs in the vmm it was taken
/// of.
pub(super) struct Latest {
    point: PointId,
    state: Saved,
    /// The own layer each region got at the point's freeze.
    own: Vec<(RegionName, MemoryLayerName)>,
    /// Whether init's library was looked at by then: a rewind undoes one it
    /// was given since, and nothing else about it.
    library_checked: bool,
    /// The frozen layer that heads each disk, by its block's name, and the
    /// layer the disk writes to since, once its storage server said it.
    tops: BTreeMap<BlockName, LayerName>,
    lives: BTreeMap<String, String>,
    storage: Option<Storage>,
    rewinds: u32,
}

impl Latest {
    pub(super) fn of(
        point: &PointId,
        taken: &Taken,
        regions: &[HeldRegion],
        frozen: &[crate::memory::Made],
        library_checked: bool,
    ) -> Self {
        Self {
            point: point.clone(),
            state: taken.state.clone(),
            own: regions
                .iter()
                .zip(frozen)
                .map(|(region, made)| (region.name.clone(), made.own.clone()))
                .collect(),
            library_checked,
            tops: taken.tops.clone(),
            lives: BTreeMap::new(),
            storage: None,
            rewinds: 0,
        }
    }

    /// Whether what the machine wrote in `regions` since the point is all in
    /// the layers its freeze put on top.
    fn stands(&self, regions: &[HeldRegion]) -> bool {
        regions.len() == self.own.len()
            && regions.iter().zip(&self.own).all(|(region, (name, own))| {
                !region.unsure && region.name == *name && region.own == *own
            })
    }

    /// Why the machine's disks are not what they were at the point, by what
    /// their storage server says of them; None when they are.
    fn disks_since(
        &mut self,
        disks: &[Disk],
        said: Vec<virtax_storage::written_answer::Volume>,
    ) -> Option<String> {
        for disk in disks {
            let volume = disk.volume.0.as_str();
            let Some(said) = said.iter().find(|said| said.volume == volume) else {
                return Some(format!(
                    "its storage server says nothing of its disk {volume}"
                ));
            };
            if said.written {
                return Some(format!(
                    "its disk {volume} was written since, and no disk is put back: a machine made with VIRTAX_ROOT=memory writes none under /"
                ));
            }
            // Not written since it was last frozen: which must be for this
            // point. The layer below it may be merged into another after,
            // and the one it writes to then stays.
            let known = self.lives.get(volume);
            let top = self.tops.get(&disk.name);
            if known.is_some_and(|live| *live != said.live)
                || (known.is_none() && top.is_some_and(|top| top.0 != said.top))
            {
                return Some(format!("its disk {volume} was frozen again since"));
            }
            self.lives.insert(volume.to_owned(), said.live.clone());
        }
        None
    }

    fn undo(&self) -> vmm::rewind_request::Undo {
        match (self.rewinds + 1).is_multiple_of(SHEDS_EVERY) {
            true => vmm::rewind_request::Undo::Drop,
            false => vmm::rewind_request::Undo::Copy,
        }
    }
}

/// Whether a point of `id` other than `latest` is asked for and still to be
/// taken by this worker.
fn point_to_come(state: &State, id: &MachineId, latest: Option<&PointId>) -> bool {
    state.points.iter().any(|(point, found)| {
        found.of == *id
            && found.kept == Kept::ForCallers
            && found.taken.is_none()
            && !found.failed
            && Some(point) != latest
    })
}

fn refused(why: impl Into<String>) -> NotRewound {
    NotRewound::Refused(why.into())
}

impl<C: Cluster, P: Processes> Hand<C, P> {
    pub(super) async fn rewind(
        &mut self,
        id: &MachineId,
        point: Option<&PointId>,
    ) -> Result<Rewound, NotRewound> {
        let asked = Instant::now();
        if let Some(why) = self.parts.cluster.held() {
            return Err(refused(format!(
                "this worker cannot follow the cluster: {why}"
            )));
        }
        let state = self.parts.cluster.state();
        let found = state
            .machines
            .get(id)
            .filter(|found| found.on.as_ref() == Some(&self.node()))
            .ok_or(NotRewound::NotHere)?
            .clone();
        let still = self
            .shared
            .gate
            .hold(id)
            .map_err(|why| refused(format!("{why:#}")))?;
        self.may_rewind(id, &state, &found, point)?;
        let rewound = self.rewind_held(id, &found).await;
        drop(still);
        let (rewound, times) = rewound?;
        self.tell(id, &found);
        tracing::info!(
            %id,
            point = %rewound.point,
            pages = rewound.pages,
            held_still_us = rewound.held_still_us,
            steps_us = times.join(" "),
            total_us = asked.elapsed().as_micros(),
            "the machine is put back to its latest point where it runs"
        );
        Ok(rewound)
    }

    /// Refuses a rewind before the machine is held, when it is known that it
    /// cannot be.
    fn may_rewind(
        &self,
        id: &MachineId,
        state: &State,
        found: &Machine,
        point: Option<&PointId>,
    ) -> Result<(), NotRewound> {
        let running = self.running.as_ref().ok_or(NotRewound::NotHere)?;
        if found.moving.is_some() || found.arriving.is_some() {
            return Err(refused("it is moving"));
        }
        if running.phase != Phase::Running || found.wanted != Phase::Running {
            return Err(refused("it does not run, or is asked not to"));
        }
        let latest = running.latest.as_ref();
        if point_to_come(state, id, latest.map(|latest| &latest.point)) {
            return Err(NotRewound::NotYet);
        }
        let latest = latest.ok_or_else(|| {
            refused("no point was taken of it since it started here, or since this worker did")
        })?;
        if let Some(point) = point
            && *point != latest.point
        {
            return Err(refused(format!(
                "its latest point is {}, and it goes back to no other",
                latest.point
            )));
        }
        if let Some(why) = alter::change_under_way(&running.has, running.phase, found) {
            return Err(refused(why));
        }
        let stands = lock(&self.held)
            .0
            .get(id)
            .is_some_and(|held| latest.stands(&held.regions));
        if !stands {
            return Err(refused(
                "it was frozen again since its latest point, by a move or a hibernation that did not end",
            ));
        }
        Ok(())
    }

    /// Holds the machine, puts it back and lets it run on; on any refusal it
    /// runs on as it was.
    async fn rewind_held(
        &mut self,
        id: &MachineId,
        found: &Machine,
    ) -> Result<(Rewound, Vec<String>), NotRewound> {
        let mut last = Instant::now();
        let mut times = Vec::new();
        let mut mark = |step: &str| {
            times.push(format!("{step}={}", last.elapsed().as_micros()));
            last = Instant::now();
        };
        let blocks = self.parts.paths.blocks.clone();
        let running = self.running.as_mut().ok_or(NotRewound::NotHere)?;
        let latest = running.latest.as_mut().ok_or(NotRewound::NotHere)?;
        // As for a capture: a moment of the start is told before it is undone.
        if found.begin.is_some() {
            moment_told(id, &running.after, &running.orders).await;
        }
        mark("moment");
        let held = Instant::now();
        let paused = running
            .orders
            .pause(vmm::PauseRequest { quiet: true })
            .await;
        if let Err(status) = paused {
            let why = format!("its vmm refused to pause it: {}", status.message());
            // It may hold it all the same: a machine that runs refuses this.
            if let Err(status) = running.orders.resume(vmm::ResumeRequest {}).await {
                tracing::debug!(%id, why = status.message(), "a machine that was not paused is not resumed");
            }
            return Err(refused(why));
        }
        running.phase = Phase::Paused;
        runs::paused_said(&self.shared.runs, id);
        mark("pause");
        let volumes: Vec<String> = found
            .disks
            .iter()
            .map(|disk| disk.volume.0.clone())
            .collect();
        let said = match volumes.is_empty() {
            true => Ok(Vec::new()),
            false => {
                let storage = latest
                    .storage
                    .get_or_insert_with(|| Storage::new(virtax_program::unix_channel(&blocks)));
                let asked = storage.written(virtax_storage::WrittenRequest { volumes });
                // The machine is held still meanwhile.
                match tokio::time::timeout(STORAGE_ANSWERS, asked).await {
                    Ok(answer) => answer.map(|answer| answer.into_inner().volumes),
                    Err(_) => Err(tonic::Status::deadline_exceeded(
                        "it did not answer in time",
                    )),
                }
            }
        };
        mark("disks");
        let refusal = match said {
            Ok(said) => latest.disks_since(&found.disks, said),
            Err(status) => Some(format!(
                "its storage server does not say whether its disks were written: {}",
                status.message()
            )),
        };
        if let Some(why) = refusal {
            self.runs_on(id).await?;
            return Err(refused(why));
        }
        let undo = latest.undo();
        let rewound = running
            .orders
            .rewind(vmm::RewindRequest {
                state: latest.state.0.clone(),
                undo: undo.into(),
                own: latest.own.iter().map(|(_, own)| own.to_string()).collect(),
            })
            .await;
        mark("rewind");
        let rewound = match rewound {
            Ok(rewound) => rewound.into_inner(),
            Err(status) => return Err(self.not_rewound(id, &status).await),
        };
        latest.rewinds = latest.rewinds.wrapping_add(1);
        let point = latest.point.clone();
        self.forget_since();
        if let Err(NotRewound::Refused(why)) = self.runs_on(id).await {
            return Err(refused(format!(
                "it was put back to its point {point} all the same: {why}"
            )));
        }
        mark("resume");
        Ok((
            Rewound {
                point,
                pages: rewound.dropped + rewound.copied,
                held_still_us: u64::try_from(held.elapsed().as_micros()).unwrap_or(u64::MAX),
            },
            times,
        ))
    }

    /// Forgets what init was told since the point: that is undone with the
    /// machine's memory, and what init drew from the host as it started is
    /// told it anew. Before the machine runs on: should it not yet, it is
    /// told once it does.
    fn forget_since(&mut self) {
        let Some(running) = self.running.as_mut() else {
            return;
        };
        running.telling = None;
        running.ends = None;
        running.told_begin = std::sync::Arc::default();
        let checked = running
            .latest
            .as_ref()
            .is_some_and(|latest| latest.library_checked);
        running.library_checked = std::sync::Arc::new(checked.into());
        running.after.send_replace(Moment::Waiting {
            moment: virtax_init_proto::init::Hook::AfterStartFromPoint,
            since: Instant::now(),
            holds: false,
        });
    }

    /// Lets the machine, held here, run on.
    async fn runs_on(&mut self, id: &MachineId) -> Result<(), NotRewound> {
        match self.order(id, Steer::Resume).await {
            Ok(()) => Ok(()),
            Err(error) => {
                self.stays_paused(id, &super::HeldFor::Point, &error);
                Err(refused(format!(
                    "it was held and does not run on yet: {error:#}; it is tried again"
                )))
            }
        }
    }

    /// What a rewind the vmm did not make leaves: a machine nothing of which
    /// was changed runs on; one put back in part never does, and is stopped,
    /// for the cluster to start it from its disks as after any vmm's end.
    async fn not_rewound(&mut self, id: &MachineId, status: &tonic::Status) -> NotRewound {
        let unchanged =
            virtax_program::failure_detail::<vmm::NotRewound>(status, "virtax.vmm.NotRewound")
                .map(|not| not.why)
                .or_else(|| {
                    (status.code() == tonic::Code::Unimplemented)
                        .then(|| String::from("its vmm is of a build that cannot"))
                });
        if let Some(why) = unchanged {
            return match self.runs_on(id).await {
                Ok(()) => refused(why),
                Err(not) => not,
            };
        }
        tracing::error!(%id, why = status.message(), "a rewind was not made whole: the machine is stopped, and starts again from its disks");
        if let Some(running) = self.running.as_mut() {
            running.latest = None;
        }
        if let Err(error) = self.order(id, Steer::Stop { power_button: None }).await {
            tracing::error!(%id, "it could not be stopped either, and its vmm never lets it run on: {error:#}");
        }
        refused(format!(
            "{}; it was stopped and starts again from its disks: a machine can be started from the point",
            status.message()
        ))
    }
}
