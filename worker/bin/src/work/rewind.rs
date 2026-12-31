//! A machine put back to a point where it runs: the same vmm, tap and
//! addresses, with the memory, processors and devices of the point.
//!
//! For its latest point the host module undoes only the pages the machine
//! wrote since, which are all in its regions' own layers for as long as those
//! are the ones the point's freeze put on top. For any other point that began
//! where it did, an earlier one or one of another machine, its regions are put
//! on the point's layers instead, and only the pages of the layers that differ
//! are given up. Where they go is kept before its vmm is asked, so that a
//! worker started in between knows which layers they are on.
//!
//! Its disks go back with it: what each wrote since the point's freeze is
//! undone by the storage server, after the memory. Until the memory is
//! touched the machine can still be refused, and runs on as it was; so what
//! an undo of the disks needs to read is read by then. From then on its vmm
//! holds it until the disks are undone, and says which are not to whoever
//! asks it to resume: this worker again, or one started after it.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use virtax_vmm as vmm;

use super::{
    Cluster, Goes, Hand, HeldRegion, MOST_LAYERS, Moment, Processes, Shared, Steer, alter, durable,
    fresh, lock, moment_told, runs,
};
use crate::names::*;
use crate::peers::{NotRewound, Rewound, Turn};
use crate::state::{
    Boot, Change, Disk, Kept, Machine, Net, Phase, Point, Region, Saved, State, Taken,
};

type Storage = virtax_storage::storage_client::StorageClient<tonic::transport::Channel>;

/// The pages a machine writes again after each rewind are copied over and
/// kept, so that it writes them without a fault; those it wrote once and
/// never again are kept too. One rewind in this many gives all of them up.
const SHEDS_EVERY: u32 = 256;

/// How long the storage server is given to say what the machine's disks wrote
/// and to read what lies below it: asked first while the machine runs, less
/// than its caller waits, and again once it is held, when little is left to
/// read.
const STORAGE_READS: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 8 });
const STORAGE_ANSWERS: Duration = Duration::from_secs(5);

/// How long it undoes that before it says how much is left; how long its
/// answer is waited for, a last write of a log over its bound included; and
/// for how long it is asked to go on before the machine is left held, to be
/// tried again.
const STORAGE_UNDOES: Duration = Duration::from_secs(5);
const STORAGE_UNDONE: Duration = Duration::from_secs(20);
const DISKS_UNDONE: Duration = Duration::from_secs(60);

/// How long what a point on other layers needs is waited for, while the
/// machine runs: its state, which this worker mostly has.
const POINT_COMES: Duration = Duration::from_secs(8);

/// A machine is refused a point when more than this has to be copied for its
/// disks to be as they were there: it is held still meanwhile. None is for the
/// latest point of its own.
const DISKS_MOST: u64 = 1 << 30;

/// The point a machine's memory stands on: the one taken of it last, or the
/// one it was put back to since.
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
    /// The point's volume of each disk, by the machine's, for a point that is
    /// not the last one the disks were frozen for.
    onto: BTreeMap<String, String>,
    storage: Option<Storage>,
    rewinds: u32,
}

/// Where a machine put on other layers goes.
struct Other {
    latest: Latest,
    regions: Vec<Goes>,
    /// The nets of the machine the point is of, when that is another one.
    former: Vec<Net>,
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
            onto: BTreeMap::new(),
            storage: None,
            rewinds: 0,
        }
    }

    /// Asks the storage server at `blocks` which layer each of `disks` writes
    /// to, right after the point: in time the one below may be merged into
    /// another, and no longer tell. One not told is learnt at a rewind.
    pub(super) async fn learns(&mut self, blocks: &Path, disks: &[Disk]) {
        let Ok(said) = self.written(blocks, disks, 0, STORAGE_ANSWERS).await else {
            return;
        };
        for disk in disks {
            if let Some(top) = self.tops.get(&disk.name)
                && let Some(said) = said.iter().find(|said| said.volume == disk.volume.0)
                && top.0 == said.top
            {
                self.lives.insert(said.volume.clone(), said.live.clone());
            }
        }
    }

    /// What `disks` wrote since they were last frozen, all that lies below it
    /// read when it is no more than `most`.
    async fn written(
        &mut self,
        blocks: &Path,
        disks: &[Disk],
        most: u64,
        within: Duration,
    ) -> Result<Vec<virtax_storage::written_answer::Volume>, String> {
        if disks.is_empty() {
            return Ok(Vec::new());
        }
        let storage = self
            .storage
            .get_or_insert_with(|| Storage::new(virtax_program::unix_channel(blocks)));
        let asked = storage.written(virtax_storage::WrittenRequest {
            volumes: disks.iter().map(|disk| disk.volume.0.clone()).collect(),
            most,
            within_ms: within.as_millis() as u64,
            onto: self.onto.clone().into_iter().collect(),
        });
        let why = match tokio::time::timeout(within, asked).await {
            Ok(Ok(answer)) => {
                let said = answer.into_inner().volumes;
                let as_asked = said.iter().all(|said| {
                    self.onto.get(&said.volume).map_or("", String::as_str) == said.onto
                });
                match as_asked {
                    true => return Ok(said),
                    false => String::from("it is of a build that knows a disk's last freeze alone"),
                }
            }
            Ok(Err(status)) => status.message().to_owned(),
            Err(_) => String::from("it did not answer in time"),
        };
        Err(format!(
            "its storage server does not say what its disks wrote: {why}"
        ))
    }

    /// Whether what the machine wrote in `regions` since the point is all in
    /// the layers its freeze put on top.
    fn stands(&self, regions: &[HeldRegion]) -> bool {
        regions.len() == self.own.len()
            && regions.iter().zip(&self.own).all(|(region, (name, own))| {
                !region.unsure && region.name == *name && region.own == *own
            })
    }

    /// What is to be undone on the machine's disks for them to be what they
    /// were at the point, by what their storage server says of them; or why
    /// they cannot be.
    fn disks_since(
        &mut self,
        disks: &[Disk],
        said: Vec<virtax_storage::written_answer::Volume>,
    ) -> Result<Vec<vmm::OwedDisk>, String> {
        let copies: u64 = said
            .iter()
            .map(|said| said.copies.unwrap_or(said.bytes))
            .sum();
        let mut undo = Vec::new();
        for disk in disks {
            let volume = disk.volume.0.as_str();
            let Some(said) = said.iter().find(|said| said.volume == volume) else {
                return Err(format!(
                    "its storage server says nothing of its disk {volume}"
                ));
            };
            // What it wrote is said since it was last frozen: which must be
            // for this point. The layer below it may be merged into another
            // after, and the one it writes to then stays.
            let known = self.lives.get(volume);
            let top = self.tops.get(&disk.name);
            if known.is_some_and(|live| *live != said.live)
                || (known.is_none() && top.is_some_and(|top| top.0 != said.top))
            {
                return Err(format!("its disk {volume} was frozen again since"));
            }
            self.lives.insert(volume.to_owned(), said.live.clone());
            if said.bytes > 0 {
                undo.push(vmm::OwedDisk {
                    volume: volume.to_owned(),
                    live: said.live.clone(),
                    onto: self.onto.get(volume).cloned().unwrap_or_default(),
                });
            }
        }
        if copies > DISKS_MOST {
            return Err(format!(
                "{} MiB of its disks would have to be copied, and at most {} are",
                copies >> 20,
                DISKS_MOST >> 20
            ));
        }
        Ok(undo)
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

/// Why a machine built as `found`, in `regions`, cannot be put to `point`,
/// which is not the one it stands on; nothing when it can.
fn unlike(
    id: &MachineId,
    found: &Machine,
    regions: &[HeldRegion],
    point: &Point,
    taken: &Taken,
) -> Option<&'static str> {
    let names = |nets: &[Net]| nets.iter().map(|net| net.name.clone()).collect::<Vec<_>>();
    let blocks = |disks: &[Disk]| {
        let names = disks.iter().map(|disk| disk.name.clone());
        names.collect::<std::collections::BTreeSet<_>>()
    };
    let (now, then) = (&found.shape, &point.shape);
    if (now.cpus, now.memory) != (then.cpus, then.memory) {
        return Some("it had other processors or another size of memory then");
    }
    if names(&now.nets) != names(&then.nets) || blocks(&found.disks) != blocks(&taken.disks) {
        return Some("it had other disks or nets then");
    }
    if point.of != *id && matches!(found.boot, Boot::Firmware { .. }) {
        return Some("a machine started by firmware goes back to points of its own alone");
    }
    let same = |(held, region): (&HeldRegion, &Region)| {
        (held.at, held.size) == (region.at, region.size)
            && held.under.first().is_some()
            && held.under.first() == region.layers.first()
    };
    if regions.len() != taken.memory.len() || !regions.iter().zip(&taken.memory).all(same) {
        return Some("their memory did not begin as the same");
    }
    if taken
        .memory
        .iter()
        .any(|region| region.layers.len() + 1 >= MOST_LAYERS)
    {
        return Some("too many points lie under it");
    }
    None
}

fn refused(why: impl Into<String>) -> NotRewound {
    NotRewound::Refused(why.into())
}

impl<C: Cluster, P: Processes> Shared<C, P> {
    /// Keeps where the regions of a machine about to be put on other layers
    /// go.
    fn goes(&self, id: &MachineId, regions: &[Goes]) {
        if let Some(held) = lock(&self.held).0.get_mut(id) {
            for (region, goes) in held.regions.iter_mut().zip(regions) {
                region.goes = Some(goes.clone());
            }
        }
        self.keep_held(durable::Keeping::Synced);
    }

    /// What its vmm is told of where they go.
    fn puts(&self, id: &MachineId, regions: &[Goes]) -> Vec<vmm::rewind_request::Onto> {
        let held = lock(&self.held);
        let own = held.0.get(id).into_iter().flat_map(|held| &held.regions);
        own.zip(regions)
            .map(|(region, goes)| vmm::rewind_request::Onto {
                own: region.own.to_string(),
                over: goes.under.iter().map(ToString::to_string).collect(),
                new: goes.own.to_string(),
            })
            .collect()
    }

    /// The regions stay where they are.
    fn stays(&self, id: &MachineId) {
        if let Some(held) = lock(&self.held).0.get_mut(id) {
            for region in &mut held.regions {
                region.goes = None;
            }
        }
        self.keep_held(durable::Keeping::InHeldStill);
    }

    /// The regions are where they went. Not synced: until it is, what was
    /// kept before says the same with what the host module has.
    fn went(&self, id: &MachineId, former: Vec<Net>) {
        let regions = {
            let mut held = lock(&self.held);
            let Some(held) = held.0.get_mut(id) else {
                return;
            };
            held.former = former;
            for region in &mut held.regions {
                region.went();
            }
            held.regions.iter().map(HeldRegion::region).collect()
        };
        self.keep_held(durable::Keeping::InHeldStill);
        self.parts.cluster.register(Change::Regions {
            machine: id.clone(),
            regions,
        });
    }
}

impl<C: Cluster, P: Processes> Hand<C, P> {
    pub(super) async fn rewind(
        &mut self,
        id: &MachineId,
        point: Option<&PointId>,
        turn: &Turn,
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
        let other = match point {
            Some(point) if !self.stands_on(id, point) => {
                let other = self.other(id, &state, &found, point);
                let other = tokio::time::timeout(POINT_COMES, other).await;
                Some(other.map_err(|_| refused("what its point needs is not here in time"))??)
            }
            _ => None,
        };
        let goes = other.is_some();
        let rewound = self.rewind_held(id, &found, other, turn).await;
        // One put back in part is stopped, wherever its memory is by then.
        if goes && matches!(&rewound, Err(not) if !matches!(not, NotRewound::Stopped(_))) {
            self.stays(id);
        }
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
            "the machine is put back to a point where it runs"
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
        if let Some(why) = alter::change_under_way(&running.has, running.phase, found) {
            return Err(refused(why));
        }
        // A point named need not be the one it stands on.
        if point.is_some() {
            return Ok(());
        }
        let latest = latest.ok_or_else(|| {
            refused("no point was taken of it since it started here, or since this worker did")
        })?;
        if !self.stands_on(id, &latest.point) {
            return Err(refused(
                "it was frozen again since its latest point, by a move or a hibernation that did not end",
            ));
        }
        Ok(())
    }

    /// Whether what the machine wrote since `point` is all in its regions'
    /// own layers.
    fn stands_on(&self, id: &MachineId, point: &PointId) -> bool {
        let latest = self.running.as_ref().and_then(|it| it.latest.as_ref());
        latest
            .filter(|latest| latest.point == *point)
            .is_some_and(|latest| {
                let held = lock(&self.held);
                held.0
                    .get(id)
                    .is_some_and(|held| latest.stands(&held.regions))
            })
    }

    /// All that putting the machine to `point`, on other layers than it stands
    /// on, takes from outside of it; or why it cannot be, before anything of
    /// it is touched.
    async fn other(
        &mut self,
        id: &MachineId,
        state: &State,
        found: &Machine,
        point: &PointId,
    ) -> Result<Other, NotRewound> {
        let to = state
            .points
            .get(point)
            .filter(|to| to.kept == Kept::ForCallers && !to.failed)
            .ok_or_else(|| refused(format!("there is no point {point} to put it back to")))?;
        let taken = to.taken.as_ref().ok_or(NotRewound::NotYet)?;
        let regions = lock(&self.held)
            .0
            .get(id)
            .map(|held| held.regions.clone())
            .unwrap_or_default();
        if regions.is_empty() || regions.iter().any(|region| region.unsure) {
            return Err(refused("the layers its memory stands on are not known"));
        }
        if let Some(why) = unlike(id, found, &regions, to, taken) {
            return Err(refused(format!("it cannot go to {point}: {why}")));
        }
        // From here on none of them is given up, whoever else had them.
        let layers = || taken.memory.iter().flat_map(|region| &region.layers);
        self.uses(layers().cloned());
        // Those no machine here is on were given up once the pool had them:
        // brought again while this one runs.
        let absent: Vec<MemoryLayerName> = layers()
            .filter(|layer| self.parts.memory.held(layer).is_err())
            .cloned()
            .collect();
        if !absent.is_empty() {
            self.bring(Some(id), &absent).await.map_err(|error| {
                refused(format!(
                    "the memory of {point} is not brought here: {error:#}"
                ))
            })?;
        }
        let sent = lock(&self.sent).get(point).cloned();
        let saved = match sent {
            Some(sent) => sent,
            None => self
                .fetch_whole(Some(id), point)
                .await
                .map_err(|error| refused(format!("the state of {point} is not read: {error:#}")))?,
        };
        let goes: Vec<Goes> = taken
            .memory
            .iter()
            .map(|region| Goes {
                under: region.layers.clone(),
                own: MemoryLayerName::from(fresh(&id.0)),
            })
            .collect();
        let volume = |disk: &Disk| {
            let theirs = taken.disks.iter().find(|then| then.name == disk.name)?;
            Some((disk.volume.0.clone(), theirs.volume.0.clone()))
        };
        let before = self
            .running
            .as_mut()
            .and_then(|running| running.latest.as_mut());
        let (storage, rewinds) = match before {
            Some(latest) => (latest.storage.take(), latest.rewinds),
            None => (None, 0),
        };
        Ok(Other {
            latest: Latest {
                point: point.clone(),
                state: saved,
                own: regions
                    .iter()
                    .zip(&goes)
                    .map(|(region, goes)| (region.name.clone(), goes.own.clone()))
                    .collect(),
                // Looked at once it runs from there: it may be of any time.
                library_checked: false,
                tops: BTreeMap::new(),
                lives: BTreeMap::new(),
                onto: found.disks.iter().filter_map(volume).collect(),
                storage,
                // The pages it keeps go with it to the other layers.
                rewinds,
            },
            regions: goes,
            former: match to.of == *id {
                true => Vec::new(),
                false => to.shape.nets.clone(),
            },
        })
    }

    /// Holds the machine, puts it back and lets it run on; on any refusal it
    /// runs on as it was.
    async fn rewind_held(
        &mut self,
        id: &MachineId,
        found: &Machine,
        other: Option<Other>,
        turn: &Turn,
    ) -> Result<(Rewound, Vec<String>), NotRewound> {
        let mut last = Instant::now();
        let mut times = Vec::new();
        let mut mark = |step: &str| {
            times.push(format!("{step}={}", last.elapsed().as_micros()));
            last = Instant::now();
        };
        let blocks = self.parts.paths.blocks.clone();
        let (mut going, regions, former) = match other {
            Some(other) => (Some(other.latest), other.regions, other.former),
            None => (None, Vec::new(), Vec::new()),
        };
        let shared = std::sync::Arc::clone(&self.shared);
        let running = self.running.as_mut().ok_or(NotRewound::NotHere)?;
        let latest = match &mut going {
            Some(going) => going,
            None => running.latest.as_mut().ok_or(NotRewound::NotHere)?,
        };
        // While it runs, so that one that is refused is not held for it, and
        // one that wrote much not while that is read.
        let said = latest
            .written(&blocks, &found.disks, DISKS_MOST, STORAGE_READS)
            .await
            .map_err(NotRewound::Refused)?;
        latest
            .disks_since(&found.disks, said)
            .map_err(NotRewound::Refused)?;
        mark("read");
        if !regions.is_empty() {
            shared.goes(id, &regions);
            mark("goes");
        }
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
            // It may hold it all the same, as when only its disks would not
            // be quiet: it is let run on, and tried again if it does not.
            if let Err(status) = running.orders.resume(vmm::ResumeRequest::default()).await
                && !runs_already(&status)
            {
                running.phase = Phase::Paused;
                self.runs_on(id).await?;
            }
            return Err(refused(why));
        }
        running.phase = Phase::Paused;
        runs::paused_said(&self.shared.runs, id);
        mark("pause");
        let said = latest
            .written(&blocks, &found.disks, DISKS_MOST, STORAGE_ANSWERS)
            .await;
        mark("disks");
        let disks = said.and_then(|said| latest.disks_since(&found.disks, said));
        let disks = match disks {
            Ok(disks) => disks,
            Err(why) => {
                self.runs_on(id).await?;
                return Err(refused(why));
            }
        };
        if !turn.begin() {
            self.runs_on(id).await?;
            return Err(NotRewound::Late);
        }
        let undo = latest.undo();
        let state = latest.state.0.clone();
        let names = |own: &[(RegionName, MemoryLayerName)]| {
            own.iter().map(|(_, own)| own.to_string()).collect()
        };
        let request = match regions.is_empty() {
            true => vmm::RewindRequest {
                state,
                undo: undo.into(),
                own: names(&latest.own),
                disks,
                onto: Vec::new(),
            },
            false => vmm::RewindRequest {
                state,
                undo: undo.into(),
                own: Vec::new(),
                disks,
                onto: shared.puts(id, &regions),
            },
        };
        let rewound = running.orders.rewind(request).await;
        mark("rewind");
        let rewound = match rewound {
            Ok(rewound) => rewound.into_inner(),
            Err(status) => return Err(self.not_rewound(id, &status).await),
        };
        latest.rewinds = latest.rewinds.wrapping_add(1);
        let point = latest.point.clone();
        if let Some(going) = going {
            running.latest = Some(going);
            shared.went(id, former);
            mark("kept");
        }
        self.forget_since();
        if let Err(NotRewound::Held(why)) = self.runs_on(id).await {
            return Err(NotRewound::Held(format!(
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
                Err(NotRewound::Held(format!(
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
        self.stopped(id, status.message()).await
    }

    /// Stops a machine put back in part: it never runs on as it is.
    async fn stopped(&mut self, id: &MachineId, why: &str) -> NotRewound {
        tracing::error!(%id, why, "a rewind was not made whole: the machine is stopped, and starts again from its disks");
        if let Some(running) = self.running.as_mut() {
            running.latest = None;
        }
        if let Err(error) = self.order(id, Steer::Stop { power_button: None }).await {
            tracing::error!(%id, "it could not be stopped either, and its vmm never lets it run on: {error:#}");
        }
        NotRewound::Stopped(format!(
            "{why}; it was stopped, and starts again from its disks as they are: a machine can be started from the point"
        ))
    }
}

/// Whether a vmm refused to resume its machine because it runs.
fn runs_already(status: &tonic::Status) -> bool {
    virtax_program::failure_detail::<virtax_machine::proto::WrongPhase>(
        status,
        "virtax.machine.WrongPhase",
    )
    .is_some_and(|wrong| wrong.phase == i32::from(virtax_machine::proto::Phase::Running))
}

/// Resumes the machine of a vmm. One put back whose disks are not yet is
/// resumed once they are: its vmm says which, so that it makes no difference
/// which worker put it back.
pub(super) async fn resumed(
    orders: &mut super::Orders,
    blocks: &Path,
) -> Result<tonic::Response<vmm::Busy>, tonic::Status> {
    match orders.resume(vmm::ResumeRequest::default()).await {
        Err(status) if let Some(disks) = owed(&status) => {
            undoes(blocks, disks).await?;
            let disks_undone = true;
            orders.resume(vmm::ResumeRequest { disks_undone }).await
        }
        answer => answer,
    }
}

/// Stops the machine of a vmm, as [`resumed`] resumes it: it starts again
/// from its disks.
pub(super) async fn stopped(
    orders: &mut super::Orders,
    blocks: &Path,
    power_button: Option<Duration>,
) -> Result<tonic::Response<vmm::Busy>, tonic::Status> {
    let stop = |disks_undone| vmm::StopRequest {
        grace: power_button.map(|grace| grace.as_secs_f64()),
        disks_undone,
    };
    match orders.stop(stop(false)).await {
        Err(status) if let Some(disks) = owed(&status) => {
            undoes(blocks, disks).await?;
            orders.stop(stop(true)).await
        }
        answer => answer,
    }
}

fn owed(status: &tonic::Status) -> Option<Vec<vmm::OwedDisk>> {
    virtax_program::failure_detail::<vmm::DisksOwed>(status, "virtax.vmm.DisksOwed")
        .map(|owed| owed.disks)
}

async fn undoes(blocks: &Path, disks: Vec<vmm::OwedDisk>) -> Result<(), tonic::Status> {
    let started = Instant::now();
    let mut storage = Storage::new(virtax_program::unix_channel(blocks));
    let bytes = undone(&mut storage, disks).await.map_err(|why| {
        tonic::Status::unavailable(format!("what it wrote to its disks is not undone: {why}"))
    })?;
    tracing::info!(
        bytes,
        undo_us = started.elapsed().as_micros(),
        "what a machine wrote to its disks since its point is undone"
    );
    Ok(())
}

/// Has the storage server undo `disks`: asked again for as long as it gets on
/// with it, and a few times more when it does not. What it undid stays undone.
async fn undone(storage: &mut Storage, disks: Vec<vmm::OwedDisk>) -> Result<u64, String> {
    let until = Instant::now() + DISKS_UNDONE;
    let volumes: Vec<_> = disks
        .into_iter()
        .map(|disk| virtax_storage::undo_request::Volume {
            volume: disk.volume,
            live: disk.live,
            onto: disk.onto,
        })
        .collect();
    let (mut bytes, mut idle) = (0, 0);
    loop {
        let asked = storage.undo(virtax_storage::UndoRequest {
            volumes: volumes.clone(),
            within_ms: STORAGE_UNDOES.as_millis() as u64,
        });
        let why = match tokio::time::timeout(STORAGE_UNDONE, asked).await {
            Ok(Ok(answer)) => {
                let answer = answer.into_inner();
                bytes += answer.bytes;
                if answer.left == 0 {
                    return Ok(bytes);
                }
                if answer.bytes > 0 {
                    idle = 0;
                }
                format!("{} MiB are left", answer.left.div_ceil(1 << 20))
            }
            Ok(Err(status)) => status.message().to_owned(),
            Err(_) => String::from("the storage server did not answer in time"),
        };
        tracing::warn!(
            why,
            "what a machine wrote to its disks is not all undone yet"
        );
        idle += 1;
        if idle > 3 || Instant::now() >= until {
            return Err(why);
        }
        tokio::time::sleep(Duration::from_millis(100) * idle).await;
    }
}
