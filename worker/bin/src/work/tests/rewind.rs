//! A machine put back to its latest point where it runs: what the worker asks
//! of the vmm and the storage server, and what it refuses.

use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::peers::{Asks, NotRewound, Rewound};

/// A storage server that says whether the disks it is asked of were written.
#[derive(Clone, Default)]
struct Disks(Arc<AtomicBool>);

#[tonic::async_trait]
impl virtax_storage::storage_server::Storage for Disks {
    async fn written(
        &self,
        request: Request<virtax_storage::WrittenRequest>,
    ) -> Result<Response<virtax_storage::WrittenAnswer>, Status> {
        Ok(Response::new(virtax_storage::WrittenAnswer {
            volumes: request
                .into_inner()
                .volumes
                .into_iter()
                .map(|volume| virtax_storage::written_answer::Volume {
                    volume,
                    live: "live".into(),
                    top: "top".into(),
                    written: self.0.load(Ordering::SeqCst),
                })
                .collect(),
        }))
    }
}

struct Bed {
    local: Arc<Local>,
    processes: Arc<FakeProcesses>,
    asks: Asks,
    disks: Disks,
    stop: CancellationToken,
    _directory: tempfile::TempDir,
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
        let (peers, asked) = crate::peers::peers();
        let worker = Worker::new(Parts {
            cluster: local.clone(),
            link: Link::open(link_at, local.clone()),
            memory: Arc::new(FakeMemory::default()),
            processes: processes.clone(),
            paths: Paths {
                vmm: "virtax-vmm".into(),
                vmms: directory.path().join("vmm"),
                blocks,
                held: directory.path().join("held.json"),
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
        tokio::spawn(worker.work(stop.clone()));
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
            asks: peers.asks(),
            disks,
            stop,
            _directory: directory,
        }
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
        for _ in 0..1000 {
            let answered = self
                .asks
                .rewind("m".into(), point.map(Into::into), 0)
                .await
                .expect("the work goes on");
            match answered {
                Err(NotRewound::NotYet) => tokio::time::sleep(Duration::from_millis(5)).await,
                answered => return answered,
            }
        }
        panic!("the point is never taken");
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

/// It goes back to no point but its latest, and to none before it has one.
#[tokio::test]
async fn a_machine_goes_back_to_its_latest_point_alone() {
    let bed = Bed::running().await;
    assert!(why(bed.rewind(None).await).contains("no point was taken"));
    bed.capture("p").await;
    bed.capture("q").await;
    let refused = why(bed.rewind(Some("p")).await);
    assert!(refused.contains("its latest point is q"), "{refused}");
    assert_eq!(bed.rewind(Some("q")).await.unwrap().point, "q".into());
    let nowhere = bed.asks.rewind("nobody".into(), None, 0).await.unwrap();
    assert_eq!(nowhere, Err(NotRewound::NotHere));
    assert_eq!(bed.vmm(|held| held.rewinds.len()), 1);
}

/// A machine whose disk was written since is refused before its memory is
/// touched, and runs on; its point is as good as before once it was not.
#[tokio::test]
async fn a_machine_whose_disk_was_written_runs_on_as_it_was() {
    let bed = Bed::running().await;
    bed.capture("p").await;
    bed.rewind(None).await.unwrap();
    bed.disks.0.store(true, Ordering::SeqCst);
    let refused = why(bed.rewind(None).await);
    assert!(refused.contains("m.root was written since"), "{refused}");
    assert!(bed.runs());
    assert_eq!(bed.vmm(|held| held.rewinds.len()), 1);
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
    let refused = why(bed.rewind(None).await);
    assert!(refused.contains("it was stopped"), "{refused}");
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
