//! A machine put back to its latest point where it runs: what the worker asks
//! of the vmm and the storage server, and what it refuses.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use super::*;
use crate::peers::{Asks, NotRewound, Rewound};

/// A storage server that says what the disks it is asked of wrote, and undoes
/// it.
#[derive(Clone, Default)]
struct Disks {
    /// The bytes each wrote.
    written: Arc<AtomicU64>,
    /// How many times it was asked to undo them, and how many of the next
    /// ones it fails.
    undone: Arc<AtomicUsize>,
    failing: Arc<AtomicUsize>,
    /// The most it undoes when asked once; all of it when 0.
    at_once: Arc<AtomicU64>,
    /// How long each answer takes it.
    slow_ms: Arc<AtomicU64>,
    /// How many times they were frozen again.
    frozen: Arc<AtomicUsize>,
    /// It takes the question and never answers.
    silent: Arc<AtomicBool>,
    /// Whether the layer below was merged into another.
    merged: Arc<AtomicBool>,
    /// It is of a build that knows of no other volume to undo a disk to.
    before: Arc<AtomicBool>,
    /// The volume the disk was last asked to read as; its own when empty.
    onto: Arc<Mutex<String>>,
}

#[tonic::async_trait]
impl virtax_storage::storage_server::Storage for Disks {
    async fn written(
        &self,
        request: Request<virtax_storage::WrittenRequest>,
    ) -> Result<Response<virtax_storage::WrittenAnswer>, Status> {
        if self.silent.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.takes_its_time().await;
        let frozen = self.frozen.load(Ordering::SeqCst);
        let request = request.into_inner();
        let asked = |volume: &str| request.onto.get(volume).cloned().unwrap_or_default();
        let onto = match self.before.load(Ordering::SeqCst) {
            true => String::new(),
            false => asked("m.root"),
        };
        *self.onto.lock().unwrap() = onto.clone();
        Ok(Response::new(virtax_storage::WrittenAnswer {
            volumes: request
                .volumes
                .into_iter()
                .map(|volume| virtax_storage::written_answer::Volume {
                    volume,
                    live: format!("live{frozen}"),
                    top: match self.merged.load(Ordering::SeqCst) {
                        true => "another".into(),
                        false => "top".into(),
                    },
                    bytes: self.written.load(Ordering::SeqCst),
                    copies: match self.before.load(Ordering::SeqCst) {
                        true => None,
                        false if onto.is_empty() => Some(0),
                        false => Some(self.written.load(Ordering::SeqCst)),
                    },
                    onto: onto.clone(),
                })
                .collect(),
        }))
    }

    async fn undo(
        &self,
        request: Request<virtax_storage::UndoRequest>,
    ) -> Result<Response<virtax_storage::UndoAnswer>, Status> {
        self.takes_its_time().await;
        let frozen = self.frozen.load(Ordering::SeqCst);
        assert_eq!(
            request.into_inner().volumes,
            [virtax_storage::undo_request::Volume {
                volume: "m.root".into(),
                live: format!("live{frozen}"),
                onto: self.onto.lock().unwrap().clone(),
            }]
        );
        self.undone.fetch_add(1, Ordering::SeqCst);
        let fails = self
            .failing
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            });
        match fails {
            Ok(_) => Err(Status::unavailable("a write failed")),
            Err(_) => {
                let written = self.written.load(Ordering::SeqCst);
                let bytes = match self.at_once.load(Ordering::SeqCst) {
                    0 => written,
                    most => most.min(written),
                };
                let left = written - bytes;
                self.written.store(left, Ordering::SeqCst);
                Ok(Response::new(virtax_storage::UndoAnswer { bytes, left }))
            }
        }
    }
}

impl Disks {
    async fn takes_its_time(&self) {
        let slow = self.slow_ms.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(slow)).await;
    }
}

struct Bed {
    local: Arc<Local>,
    processes: Arc<FakeProcesses>,
    asks: Asks,
    disks: Disks,
    stop: CancellationToken,
    /// The worker, and what ends it alone.
    working: tokio::task::JoinHandle<anyhow::Result<()>>,
    leave: CancellationToken,
    directory: tempfile::TempDir,
}

/// Starts a worker on what is in `directory`.
fn work(
    directory: &std::path::Path,
    local: &Arc<Local>,
    processes: &Arc<FakeProcesses>,
) -> (
    Asks,
    tokio::task::JoinHandle<anyhow::Result<()>>,
    CancellationToken,
) {
    let (peers, asked) = crate::peers::peers();
    let worker = Worker::new(Parts {
        cluster: local.clone(),
        link: Link::open(directory.join("link.sock"), local.clone()),
        memory: Arc::new(FakeMemory::default()),
        processes: processes.clone(),
        paths: Paths {
            vmm: "virtax-vmm".into(),
            vmms: directory.join("vmm"),
            blocks: directory.join("blocks.sock"),
            held: directory.join("held.json"),
            taps: "vx".into(),
        },
        spare: 1,
        sockets: Sockets::default(),
        maker: Some(Arc::new(FakeMaker)),
        network: None,
        nets: nets(),
    })
    .unwrap()
    .answering(asked);
    let leave = CancellationToken::new();
    (
        peers.asks(),
        tokio::spawn(worker.work(leave.clone())),
        leave,
    )
}

impl Bed {
    /// A worker that runs the machine m, on one disk.
    async fn running() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let local = Arc::new(
            Local::open(
                "worker-0".into(),
                directory.path().join("record.json"),
                || {
                    State::new(
                        64 * MIB,
                        vec![Stretch {
                            on: "pool".into(),
                            from: 0,
                            to: 1 << 30,
                        }],
                    )
                },
            )
            .unwrap(),
        );
        let stop = CancellationToken::new();
        let link_at = directory.path().join("link.sock");
        let blocks = directory.path().join("blocks.sock");
        let storage = FakeStorage {
            cluster: local.clone(),
            kept: Arc::default(),
            here: Arc::default(),
            lives: Arc::default(),
        };
        let (at, ended) = (link_at.clone(), stop.clone());
        tokio::spawn(async move {
            virtax_program::serve_unix(
                tonic::transport::Server::builder().add_service(StorageLinkServer::new(storage)),
                &at,
                ended,
            )
            .await
        });
        let disks = Disks::default();
        let (at, ended, serving) = (blocks.clone(), stop.clone(), disks.clone());
        tokio::spawn(async move {
            virtax_program::serve_unix(
                tonic::transport::Server::builder()
                    .add_service(virtax_storage::storage_server::StorageServer::new(serving)),
                &at,
                ended,
            )
            .await
        });
        let processes = Arc::new(FakeProcesses::default());
        let (asks, working, leave) = work(directory.path(), &local, &processes);
        want(
            &local,
            Want::Make {
                volume: "m.root".into(),
                wanted: Wanted::Empty { size: 64 * MIB },
            },
        )
        .await;
        want(
            &local,
            until(Awaited::Made {
                volume: "m.root".into(),
            }),
        )
        .await;
        want(
            &local,
            Want::Create {
                machine: "m".into(),
                shape: Shape {
                    cpus: 1,
                    memory: 64 * MIB,
                    boot: "root".into(),
                    nets: Vec::<Net>::new(),
                },
                boot: Boot::Kernel {
                    kernel: "/kernel".into(),
                    command_line: String::new(),
                    assets: None,
                },
                disks: vec![Disk {
                    name: "root".into(),
                    volume: "m.root".into(),
                }],
                begin: None,
            },
        )
        .await;
        want(&local, phase_of("m", Phase::Running)).await;
        Self {
            local,
            processes,
            asks,
            disks,
            stop,
            working,
            leave,
            directory,
        }
    }

    /// Ends the worker and starts another, as an update of it does: the
    /// machines' vmms stay.
    async fn starts_another_worker(&mut self) {
        self.leave.cancel();
        (&mut self.working).await.unwrap().unwrap();
        (self.asks, self.working, self.leave) =
            work(self.directory.path(), &self.local, &self.processes);
    }

    async fn runs_soon(&self) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while !self.runs() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("it runs on");
    }

    async fn capture(&self, point: &str) {
        want(
            &self.local,
            Want::Capture {
                machine: "m".into(),
                point: point.into(),
            },
        )
        .await;
    }

    /// As the worker's own service asks: again while a point is to come.
    async fn rewind(&self, point: Option<&str>) -> Result<Rewound, NotRewound> {
        self.rewind_within(point, Duration::from_secs(10)).await
    }

    async fn rewind_within(
        &self,
        point: Option<&str>,
        within: Duration,
    ) -> Result<Rewound, NotRewound> {
        for _ in 0..1000 {
            let answered = self
                .asks
                .rewind("m".into(), point.map(Into::into), 0, within)
                .await
                .expect("the work goes on");
            match answered {
                Err(NotRewound::NotYet) => tokio::time::sleep(Duration::from_millis(5)).await,
                answered => return answered,
            }
        }
        panic!("the point is never taken");
    }

    /// What the worker kept last of m's memory, on disk yet or not.
    fn held(&self) -> HeldRegion {
        let held = ["held.json.new", "held.json"]
            .into_iter()
            .find_map(|name| std::fs::read(self.directory.path().join(name)).ok())
            .unwrap();
        let mut held: BTreeMap<MachineId, HeldMachine> = serde_json::from_slice(&held).unwrap();
        let mut held = held.remove(&MachineId::from("m")).expect("it holds m");
        held.regions.pop().expect("m has memory")
    }

    fn point(&self, point: &str) -> Taken {
        let state = self.local.state();
        let taken = state.points[&PointId::from(point)].taken.clone();
        taken.expect("it was taken")
    }

    /// Looks into the vmm that holds m.
    fn vmm<T>(&self, look: impl FnOnce(&mut Held) -> T) -> T {
        let running = self.processes.running.lock().unwrap();
        let (_, vmm) = running
            .values()
            .find(|(_, vmm)| {
                vmm.0
                    .lock()
                    .unwrap()
                    .holding
                    .as_ref()
                    .is_some_and(|(machine, _)| machine.id == "m")
            })
            .expect("a vmm holds the machine");
        look(&mut vmm.0.lock().unwrap())
    }

    fn runs(&self) -> bool {
        self.vmm(|held| {
            held.holding
                .as_ref()
                .is_some_and(|(_, phase)| *phase == i32::from(machine::Phase::Running))
        })
    }
}

impl Drop for Bed {
    fn drop(&mut self) {
        self.stop.cancel();
        self.leave.cancel();
    }
}

fn why(answered: Result<Rewound, NotRewound>) -> String {
    match answered {
        Err(NotRewound::Refused(why)) => why,
        other => panic!("it is refused with a reason, not {other:?}"),
    }
}

/// A capture and a rewind right after it: the rewind waits for the point,
/// and the vmm is given the very state the point has, over and over, and
/// told now and then to give up the pages it keeps.
#[tokio::test]
async fn a_machine_is_put_back_to_the_point_just_asked_of_it() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    let rewound = bed.rewind(None).await.unwrap();
    assert_eq!(rewound.point, "p".into());
    assert_eq!(rewound.pages, 9);
    assert!(bed.runs());
    for _ in 1..256 {
        bed.rewind(Some("p")).await.unwrap();
    }
    let rewinds = bed.vmm(|held| std::mem::take(&mut held.rewinds));
    assert_eq!(rewinds.len(), 256);
    assert!(rewinds.iter().all(|(state, _)| *state == [7, 7, 7]));
    let drops: Vec<usize> = (0..rewinds.len())
        .filter(|at| rewinds[*at].1 == i32::from(vmm::rewind_request::Undo::Drop))
        .collect();
    assert_eq!(drops, [255]);
    assert!(bed.runs());
}

/// With no point named it goes back to its latest, which it has to have; and
/// to no point that is not there.
#[tokio::test]
async fn a_machine_goes_back_to_its_latest_point_unless_told() {
    let bed = Bed::running().await;
    assert!(why(bed.rewind(None).await).contains("no point was taken"));
    bed.capture("p").await;
    bed.capture("q").await;
    let refused = why(bed.rewind(Some("nowhere")).await);
    assert!(refused.contains("there is no point nowhere"), "{refused}");
    assert_eq!(bed.rewind(None).await.unwrap().point, "q".into());
    assert_eq!(bed.rewind(Some("q")).await.unwrap().point, "q".into());
    let nowhere = bed
        .asks
        .rewind("nobody".into(), None, 0, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(nowhere, Err(NotRewound::NotHere));
    assert_eq!(bed.vmm(|held| held.rewinds.len()), 2);
    assert!(bed.vmm(|held| held.rewound_onto.is_empty()));
}

/// Told of an earlier point it is put on that one's layers, with a new one of
/// its own, and its disk is made to read as the point's; from there a rewind
/// with no point named goes back to where it was put.
#[tokio::test]
async fn a_machine_told_of_an_earlier_point_is_put_on_its_layers() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    bed.rewind(None).await.unwrap();
    bed.capture("q").await;
    bed.rewind(None).await.unwrap();
    let before = bed.held();
    let [then] = &bed.point("p").memory[..] else {
        panic!("it has one region");
    };
    assert_eq!(before.under.len(), 2, "p and q lie under it");
    bed.disks.written.store(4096, Ordering::SeqCst);

    let rewound = bed.rewind(Some("p")).await.unwrap();
    assert_eq!(rewound.point, "p".into());
    let onto = bed.vmm(|held| held.rewound_onto.clone());
    let after = bed.held();
    assert_eq!(
        onto,
        [vmm::rewind_request::Onto {
            own: before.own.to_string(),
            over: then.layers.iter().map(ToString::to_string).collect(),
            new: after.own.to_string(),
        }]
    );
    assert!(bed.vmm(|held| held.rewound_own.is_empty()));
    assert_eq!((&after.under, &after.goes), (&then.layers, &None));
    assert_ne!(after.own, before.own);
    assert_eq!(*bed.disks.onto.lock().unwrap(), "p.root");
    assert_eq!(bed.disks.undone.load(Ordering::SeqCst), 1);
    // The cluster holds the layers it stands on for it, and no others.
    let listed = bed.local.state().machines[&MachineId::from("m")]
        .regions
        .clone();
    assert_eq!(listed, [after.region()]);

    bed.disks.written.store(4096, Ordering::SeqCst);
    assert_eq!(bed.rewind(None).await.unwrap().point, "p".into());
    assert!(bed.vmm(|held| held.rewound_onto.is_empty()));
    assert_eq!(*bed.disks.onto.lock().unwrap(), "p.root");
    assert!(bed.runs());
}

/// One that goes from point to point keeps count over all of them, and gives
/// up the pages it keeps as often as one that stays with its point.
#[tokio::test]
async fn a_machine_going_between_points_gives_up_its_pages_now_and_then() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    bed.capture("q").await;
    for at in 0..256 {
        let to = ["p", "q"][at % 2];
        assert_eq!(bed.rewind(Some(to)).await.unwrap().point, to.into());
    }
    let rewinds = bed.vmm(|held| std::mem::take(&mut held.rewinds));
    assert_eq!(rewinds.len(), 256);
    let drops: Vec<usize> = (0..rewinds.len())
        .filter(|at| rewinds[*at].1 == i32::from(vmm::rewind_request::Undo::Drop))
        .collect();
    assert_eq!(drops, [255]);
}

/// A storage server of a build before does as if it were asked of the last
/// freeze: the machine is not put where its disk would not follow.
#[tokio::test]
async fn a_machine_whose_storage_server_knows_no_other_point_runs_on_as_it_was() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    bed.capture("q").await;
    bed.rewind(None).await.unwrap();
    let before = bed.held();
    bed.disks.before.store(true, Ordering::SeqCst);
    let refused = why(bed.rewind(Some("p")).await);
    assert!(refused.contains("of a build that knows"), "{refused}");
    assert_eq!(bed.held(), before);
    assert!(bed.runs());
    assert_eq!(bed.vmm(|held| held.rewinds.len()), 1);
    bed.rewind(None).await.unwrap();
}

/// A vmm that does not put it there leaves it where it was, and so does what
/// is kept of it: it goes back to its latest point after.
#[tokio::test]
async fn a_machine_its_vmm_does_not_put_on_other_layers_stays_where_it_was() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    bed.capture("q").await;
    bed.rewind(None).await.unwrap();
    let before = bed.held();
    bed.vmm(|held| held.refuses_rewind = Some(Status::unimplemented("no such order")));
    let refused = why(bed.rewind(Some("p")).await);
    assert!(refused.contains("of a build that cannot"), "{refused}");
    assert_eq!(bed.held(), before);
    bed.vmm(|held| held.refuses_rewind = None);
    assert_eq!(bed.rewind(None).await.unwrap().point, "q".into());
}

/// What a machine wrote to its disk since the point is undone after its
/// memory, and only then: asked again when it fails once.
#[tokio::test]
async fn a_machine_s_disk_goes_back_with_it() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    bed.rewind(None).await.unwrap();
    assert_eq!(bed.disks.undone.load(Ordering::SeqCst), 0);
    bed.disks.written.store(4096, Ordering::SeqCst);
    bed.rewind(None).await.unwrap();
    assert_eq!(bed.disks.undone.load(Ordering::SeqCst), 1);
    bed.disks.written.store(4096, Ordering::SeqCst);
    bed.disks.failing.store(1, Ordering::SeqCst);
    bed.rewind(None).await.unwrap();
    assert_eq!(bed.disks.undone.load(Ordering::SeqCst), 3);
    assert!(bed.runs());
    assert_eq!(bed.vmm(|held| held.rewinds.len()), 3);
}

/// A machine with too much to copy is refused before its memory is touched.
/// None is copied for its latest point, whatever it wrote, but by a storage
/// server of a build before, which does not say.
#[tokio::test]
async fn a_machine_with_too_much_to_copy_to_its_disk_runs_on_as_it_was() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    bed.capture("q").await;
    bed.disks.written.store((1 << 30) + 512, Ordering::SeqCst);
    let refused = why(bed.rewind(Some("p")).await);
    assert!(refused.contains("at most 1024 are"), "{refused}");
    assert!(bed.runs());
    bed.disks.before.store(true, Ordering::SeqCst);
    let refused = why(bed.rewind(None).await);
    assert!(refused.contains("at most 1024 are"), "{refused}");
    assert!(bed.runs());
    assert_eq!(bed.vmm(|held| held.rewinds.len()), 0);
    assert_eq!(bed.disks.undone.load(Ordering::SeqCst), 0);
    bed.disks.before.store(false, Ordering::SeqCst);
    assert_eq!(bed.rewind(None).await.unwrap().point, "q".into());
    assert_eq!(bed.disks.undone.load(Ordering::SeqCst), 1);
}

/// A large undo is asked for again for as long as some of it is left.
#[tokio::test]
async fn a_disk_is_undone_a_part_at_a_time() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    bed.disks.written.store(10 * MIB, Ordering::SeqCst);
    bed.disks.at_once.store(MIB, Ordering::SeqCst);
    bed.rewind(None).await.unwrap();
    assert_eq!(bed.disks.undone.load(Ordering::SeqCst), 10);
    assert!(bed.runs());
}

/// Memory of the point on a disk that is not of the point never runs: the
/// machine is held, in the vmm it was put back in, until its disk is undone.
#[tokio::test]
async fn a_machine_whose_disk_is_not_undone_is_held_until_it_is() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    bed.rewind(None).await.unwrap();
    bed.vmm(|held| held.ran = false);
    bed.disks.written.store(4096, Ordering::SeqCst);
    bed.disks.failing.store(usize::MAX, Ordering::SeqCst);
    let held = bed.rewind(None).await;
    let Err(NotRewound::Held(why)) = held else {
        panic!("it is held, not {held:?}");
    };
    assert!(why.contains("put back to its point p"), "{why}");
    assert!(why.contains("a write failed"), "{why}");
    assert!(
        !bed.vmm(|held| held.ran),
        "not on a disk of after the point"
    );
    bed.disks.failing.store(0, Ordering::SeqCst);
    bed.runs_soon().await;
    assert_eq!(bed.disks.written.load(Ordering::SeqCst), 0);
    assert_eq!(bed.vmm(|held| held.rewinds.len()), 2);
    // And goes back to the same point again.
    bed.rewind(Some("p")).await.unwrap();
}

/// The worker ends between the two: the next one finds a machine whose memory
/// is of the point and whose disk is not, and undoes that before it runs.
#[tokio::test]
async fn a_worker_started_after_a_rewind_ends_it() {
    let mut bed = Bed::running().await;
    bed.capture("p").await;
    bed.rewind(None).await.unwrap();
    bed.vmm(|held| held.ran = false);
    bed.disks.written.store(4096, Ordering::SeqCst);
    bed.disks.failing.store(usize::MAX, Ordering::SeqCst);
    assert!(matches!(bed.rewind(None).await, Err(NotRewound::Held(_))));
    bed.starts_another_worker().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !bed.vmm(|held| held.ran),
        "not on a disk of after the point"
    );
    bed.disks.failing.store(0, Ordering::SeqCst);
    bed.runs_soon().await;
    assert_eq!(bed.disks.written.load(Ordering::SeqCst), 0);
}

/// The layer its disk writes to is learnt at the point: the one below may be
/// merged into another before the first rewind.
#[tokio::test]
async fn a_disk_whose_layers_are_merged_after_the_point_is_undone() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    assert!(matches!(
        bed.rewind(Some("q")).await,
        Err(NotRewound::Refused(_))
    ));
    bed.disks.merged.store(true, Ordering::SeqCst);
    bed.disks.written.store(4096, Ordering::SeqCst);
    bed.rewind(None).await.unwrap();
    assert_eq!(bed.disks.undone.load(Ordering::SeqCst), 1);
}

/// A caller told that the turn did not come never sees its machine go back
/// after; one whose rewind was begun by then is told how it ended.
#[tokio::test]
async fn a_rewind_nobody_waits_for_never_happens() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    bed.rewind(None).await.unwrap();
    bed.disks.slow_ms.store(400, Ordering::SeqCst);
    let late = bed.rewind_within(None, Duration::from_millis(100)).await;
    assert_eq!(late, Err(NotRewound::Late));
    bed.disks.slow_ms.store(0, Ordering::SeqCst);
    // The next is answered after the one called off has ended.
    bed.rewind(None).await.unwrap();
    assert!(bed.runs());
    assert_eq!(bed.vmm(|held| held.rewinds.len()), 2);

    bed.disks.written.store(4096, Ordering::SeqCst);
    bed.disks.slow_ms.store(400, Ordering::SeqCst);
    bed.rewind_within(None, Duration::from_millis(1000))
        .await
        .expect("begun before its caller would have gone");
    assert_eq!(bed.vmm(|held| held.rewinds.len()), 3);
}

/// A vmm that holds its machine and says that its disks would not be quiet:
/// the machine runs on.
#[tokio::test]
async fn a_machine_whose_disks_are_not_quiet_runs_on() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    bed.rewind(None).await.unwrap();
    bed.vmm(|held| held.fails_pause = Some(Status::unavailable("a request is out")));
    let refused = why(bed.rewind(None).await);
    assert!(refused.contains("a request is out"), "{refused}");
    assert!(bed.runs());
    bed.rewind(None).await.unwrap();
    assert_eq!(bed.vmm(|held| held.rewinds.len()), 2);
}

/// What the vmm refuses with nothing changed leaves the machine running, and
/// so does a vmm of a build before, which does not know the order.
#[tokio::test]
async fn a_machine_its_vmm_does_not_put_back_runs_on() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    bed.rewind(None).await.unwrap();
    bed.vmm(|held| {
        held.refuses_rewind = Some(virtax_program::failure(
            tonic::Code::FailedPrecondition,
            "the machine cannot be put back where it is: a disk was plugged",
            "virtax.vmm.NotRewound",
            &vmm::NotRewound {
                why: "a disk was plugged".into(),
            },
        ));
    });
    assert_eq!(why(bed.rewind(None).await), "a disk was plugged");
    assert!(bed.runs());
    bed.vmm(|held| held.refuses_rewind = Some(Status::unimplemented("")));
    assert!(why(bed.rewind(None).await).contains("a build that cannot"));
    assert!(bed.runs());
}

/// A machine put back only in part is never let run on: it is stopped, and
/// the caller is told so.
#[tokio::test]
async fn a_machine_put_back_in_part_never_runs_on() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    bed.rewind(None).await.unwrap();
    bed.vmm(|held| {
        held.ran = false;
        held.refuses_rewind = Some(virtax_program::failure(
            tonic::Code::Aborted,
            "the machine was put back only in part",
            "virtax.vmm.Torn",
            &vmm::Torn {
                why: "a register was refused".into(),
            },
        ));
    });
    let stopped = bed.rewind(None).await;
    assert!(
        matches!(&stopped, Err(NotRewound::Stopped(why)) if why.contains("it was stopped")),
        "{stopped:?}"
    );
    let ran = bed
        .processes
        .running
        .lock()
        .unwrap()
        .values()
        .any(|(_, vmm)| {
            let held = vmm.0.lock().unwrap();
            held.refuses_rewind.is_some() && held.ran
        });
    assert!(!ran, "what was put back in part does not run");
}

/// A disk frozen again since has nothing written to its newest layer, and yet
/// is not what it was at the point.
#[tokio::test]
async fn a_machine_whose_disk_was_frozen_again_runs_on_as_it_was() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    bed.rewind(None).await.unwrap();
    bed.disks.frozen.fetch_add(1, Ordering::SeqCst);
    let refused = why(bed.rewind(None).await);
    assert!(refused.contains("m.root was frozen again"), "{refused}");
    assert!(bed.runs());
    assert_eq!(bed.vmm(|held| held.rewinds.len()), 1);
}

/// A storage server that does not answer holds no machine still for good.
#[tokio::test]
async fn a_machine_whose_storage_server_is_silent_runs_on() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    bed.rewind(None).await.unwrap();
    bed.disks.silent.store(true, Ordering::SeqCst);
    let refused = why(bed.rewind(None).await);
    assert!(refused.contains("did not answer in time"), "{refused}");
    assert!(bed.runs());
}

/// The vmm is told the layers the point's freeze put on top, and no others
/// are undone.
#[tokio::test]
async fn the_layers_to_undo_are_named() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    bed.rewind(None).await.unwrap();
    let first = bed.vmm(|held| held.rewound_own.clone());
    assert!(!first.is_empty());
    bed.capture("q").await;
    bed.rewind(None).await.unwrap();
    let second = bed.vmm(|held| held.rewound_own.clone());
    assert_eq!(first.len(), second.len());
    assert!(first.iter().all(|own| !second.contains(own)));
}

/// A machine that was put back and does not run on yet is said to be put
/// back; it runs on once it can, and goes back again.
#[tokio::test]
async fn a_machine_put_back_that_does_not_run_on_yet_is_said_to_be_put_back() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    bed.rewind(None).await.unwrap();
    let refusing = &bed.processes.starts.refusing_resume;
    refusing.store(true, Ordering::SeqCst);
    let Err(NotRewound::Held(said)) = bed.rewind(None).await else {
        panic!("it is held");
    };
    assert!(
        said.contains("was put back to its point p all the same"),
        "{said}"
    );
    assert!(!bed.runs());
    refusing.store(false, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(60), async {
        while !bed.runs() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("it is resumed once it can be");
    want(&bed.local, phase_of("m", Phase::Running)).await;
    bed.rewind(None).await.unwrap();
    assert_eq!(bed.vmm(|held| held.rewinds.len()), 3);
}
