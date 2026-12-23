//! Background jobs: a priority queue, one worker, live progress and a persistent history.
//!
//! The engine locks a library while it writes, so jobs run one at a time, highest priority first, then in
//! submission order. Each job runs on a blocking thread; its progress is broadcast to every connected client
//! (`GET /api/v1/events`) and its final state is saved in the catalogue.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use cleanroom_api::{Event, Job, JobKind, JobRequest, JobState, Progress};
use cleanroom_core::catalog::Catalog;
use cleanroom_core::sorter::{PhotoSorter, SorterOptions, SENSITIVITY_LABELS};
use cleanroom_core::util::{self, Callback, Flag};
use cleanroom_store::Store;

use crate::ai::Ai;
use tokio::sync::{broadcast, Notify};

/// Number of events a slow client may lag behind before it misses some (it then reloads the job list).
const EVENT_BUFFER: usize = 1024;

/// Flags of the job being run.
struct Running {
    id: i64,
    cancel: Flag,
    pause: Flag,
}

#[derive(Default)]
struct Queue {
    /// (priority, id) of queued jobs.
    waiting: Vec<(i64, i64)>,
    running: Option<Running>,
    /// Latest state of jobs that are queued or running (progress included).
    live: HashMap<i64, Job>,
}

pub struct Jobs {
    library: PathBuf,
    store: Store,
    ai: Arc<Ai>,
    events: broadcast::Sender<Event>,
    queue: Mutex<Queue>,
    wake: Notify,
}

impl Jobs {
    /// Marks jobs left over by a previous run as interrupted, then starts the worker.
    pub async fn start(library: PathBuf, store: Store, ai: Arc<Ai>) -> Result<Arc<Self>> {
        let interrupted = store.interrupt_unfinished_jobs(&util::now()).await?;
        if interrupted > 0 {
            log::warn!("{interrupted} job(s) were interrupted by the previous shutdown");
        }
        let (events, _) = broadcast::channel(EVENT_BUFFER);
        let jobs = Arc::new(Self { library, store, ai, events, queue: Mutex::default(), wake: Notify::new() });
        let worker = jobs.clone();
        tokio::spawn(async move { worker.work().await });
        Ok(jobs)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    fn publish(&self, event: Event) {
        let _ = self.events.send(event); // no subscriber: nothing to do
    }

    /// Queues a job after checking its parameters.
    pub async fn submit(&self, request: JobRequest) -> Result<Job, String> {
        validate(&request)?;
        let job = self.store.create_job(&request, &util::now()).await.map_err(|e| format!("{e:#}"))?;
        {
            let mut queue = self.queue.lock().unwrap();
            queue.waiting.push((job.priority, job.id));
            queue.live.insert(job.id, job.clone());
        }
        self.publish(Event::Job { job: job.clone() });
        self.wake.notify_one();
        Ok(job)
    }

    /// Recent jobs, with the live state of those queued or running.
    pub async fn list(&self, limit: i64) -> Result<Vec<Job>> {
        let mut jobs = self.store.jobs(limit).await?;
        let queue = self.queue.lock().unwrap();
        for job in &mut jobs {
            if let Some(live) = queue.live.get(&job.id) {
                *job = live.clone();
            }
        }
        Ok(jobs)
    }

    pub async fn get(&self, id: i64) -> Result<Option<Job>> {
        if let Some(job) = self.queue.lock().unwrap().live.get(&id) {
            return Ok(Some(job.clone()));
        }
        self.store.job(id).await
    }

    /// Cancels a queued job at once, or asks the running one to stop at its next checkpoint.
    pub async fn cancel(&self, id: i64) -> Result<Option<Job>> {
        let removed = {
            let mut queue = self.queue.lock().unwrap();
            if let Some(running) = queue.running.as_ref().filter(|r| r.id == id) {
                running.cancel.set();
                running.pause.clear();
                return Ok(queue.live.get(&id).cloned());
            }
            let before = queue.waiting.len();
            queue.waiting.retain(|(_, waiting)| *waiting != id);
            let removed = queue.waiting.len() != before;
            if removed {
                queue.live.remove(&id);
            }
            removed
        };
        if removed {
            self.store.update_job(id, JobState::Cancelled, None, Some(&util::now()), None, None).await?;
            if let Some(job) = self.store.job(id).await? {
                self.publish(Event::Job { job });
            }
        }
        self.get(id).await
    }

    /// Pauses (true) or resumes (false) the running job.
    pub fn pause(&self, id: i64, paused: bool) -> Option<Job> {
        let mut queue = self.queue.lock().unwrap();
        let running = queue.running.as_ref().filter(|r| r.id == id)?;
        if paused { running.pause.set() } else { running.pause.clear() }
        let job = queue.live.get_mut(&id)?;
        job.state = if paused { JobState::Paused } else { JobState::Running };
        let job = job.clone();
        drop(queue);
        self.publish(Event::Job { job: job.clone() });
        Some(job)
    }

    // ------------------------------------------------------------------ worker

    async fn work(self: Arc<Self>) {
        loop {
            let next = {
                let mut queue = self.queue.lock().unwrap();
                // Highest priority first; equal priorities in submission (id) order.
                queue.waiting.sort_by_key(|(priority, id)| (-priority, *id));
                if queue.waiting.is_empty() { None } else { Some(queue.waiting.remove(0).1) }
            };
            match next {
                Some(id) => self.run(id).await,
                None => self.wake.notified().await,
            }
        }
    }

    async fn run(self: &Arc<Self>, id: i64) {
        let (cancel, pause) = (Flag::new(), Flag::new());
        let job = {
            let mut queue = self.queue.lock().unwrap();
            queue.running = Some(Running { id, cancel: cancel.clone(), pause: pause.clone() });
            let Some(job) = queue.live.get_mut(&id) else { return };
            job.state = JobState::Running;
            job.started = Some(util::now());
            job.clone()
        };
        let kind = job.kind;
        if let Err(error) = self.store.update_job(id, JobState::Running, job.started.as_deref(), None, None, None).await {
            log::error!("Job {id}: {error:#}");
        }
        self.publish(Event::Job { job: job.clone() });

        let callback = self.progress_callback(id);
        let context = Context {
            library: self.library.clone(),
            store: self.store.clone(),
            ai: self.ai.clone(),
            runtime: tokio::runtime::Handle::current(),
        };
        let outcome = tokio::task::spawn_blocking(move || execute(&context, &job, callback, cancel, pause))
            .await
            .unwrap_or_else(|panic| Err(anyhow!("the job stopped unexpectedly: {panic}")));

        let (state, error, report) = match outcome {
            Ok(report) => (JobState::Done, None, Some(report)),
            Err(error) if util::is_cancelled(&error) => (JobState::Cancelled, None, None),
            Err(error) => (JobState::Failed, Some(format!("{error:#}")), None),
        };
        let finished = util::now();
        if let Err(error) = self.store
            .update_job(id, state, None, Some(&finished), error.as_deref(), report.as_deref())
            .await
        {
            log::error!("Job {id}: {error:#}");
        }
        let final_job = {
            let mut queue = self.queue.lock().unwrap();
            queue.running = None;
            queue.live.remove(&id)
        };
        if let Ok(Some(job)) = self.store.job(id).await {
            self.publish(Event::Job { job });
        } else if let Some(mut job) = final_job {
            job.state = state;
            self.publish(Event::Job { job });
        }
        if state == JobState::Done && report.is_some() {
            self.publish(Event::LibraryChanged);
            // New photos become searchable by themselves once the search model is installed.
            if kind == JobKind::Import {
                let mut follow = Vec::new();
                if self.ai.installed() {
                    follow.push(JobKind::Index);
                }
                if self.ai.sensitive.installed(&self.ai) {
                    follow.push(JobKind::Sensitive);
                }
                if crate::ocr::installed(&self.ai) {
                    follow.push(JobKind::Ocr);
                }
                for kind in follow {
                    let request = JobRequest { kind, source: None, sensitivity: None, priority: -1 };
                    if let Err(error) = self.submit(request).await {
                        log::warn!("Could not queue {} after job {id}: {error}", kind.as_str());
                    }
                }
            }
        }
    }

    /// Engine progress, forwarded to clients and kept as the job's latest progress.
    fn progress_callback(self: &Arc<Self>, id: i64) -> Callback {
        let jobs = Arc::downgrade(self);
        Arc::new(move |phase: &str, current: usize, total: usize, message: &str| {
            let Some(jobs) = jobs.upgrade() else { return };
            let progress = Progress {
                phase: phase.to_string(),
                current: current as u64,
                total: total as u64,
                message: message.to_string(),
            };
            if let Some(job) = jobs.queue.lock().unwrap().live.get_mut(&id) {
                job.progress = Some(progress.clone());
            }
            jobs.publish(Event::Progress { id, progress });
        })
    }
}

/// Parameters a client may send, checked before anything is queued.
fn validate(request: &JobRequest) -> Result<(), String> {
    if let Some(sensitivity) = &request.sensitivity {
        if !SENSITIVITY_LABELS.iter().any(|(key, _)| key == sensitivity) {
            return Err(format!("Unknown sensitivity: {sensitivity} (expected exact, normal or large)"));
        }
    }
    match request.kind {
        JobKind::Import | JobKind::Simulate => {
            let source = request.source.as_deref().ok_or("This job needs a source folder")?;
            let source = Path::new(source);
            if !source.is_absolute() || !source.is_dir() {
                return Err("The source must be an existing folder, given as an absolute path".into());
            }
            // The engine itself refuses sources inside dedup, duplicates or .cleanroom.
            Ok(())
        }
        JobKind::Verify | JobKind::InstallModel | JobKind::Index | JobKind::InstallFaceModels | JobKind::Faces
        | JobKind::InstallSensitiveModel | JobKind::Sensitive | JobKind::InstallOcrModel | JobKind::Ocr => Ok(()),
        JobKind::Scan if request.sensitivity.as_deref() == Some("exact") => {
            Err("Searching for near-duplicates needs normal or large sensitivity".into())
        }
        JobKind::Scan => Ok(()),
    }
}

/// What a job may use besides the library.
struct Context {
    library: PathBuf,
    store: Store,
    ai: Arc<Ai>,
    runtime: tokio::runtime::Handle,
}

/// Runs one job (blocking). Returns its report as JSON text.
fn execute(context: &Context, job: &Job, callback: Callback, cancel: Flag, pause: Flag) -> Result<String> {
    let library = context.library.as_path();
    match job.kind {
        JobKind::InstallModel => return crate::ai::install(&context.ai, &context.runtime, callback, cancel),
        JobKind::Index => {
            return crate::ai::index(library, &context.store, &context.ai, &context.runtime, callback, cancel, pause)
        }
        JobKind::InstallFaceModels => return crate::faces::install(&context.ai, &context.runtime, callback, cancel),
        JobKind::InstallSensitiveModel => return crate::rules::install(&context.ai, &context.runtime, callback, cancel),
        JobKind::Sensitive => {
            return crate::rules::scan(library, &context.store, &context.ai, &context.runtime, callback, cancel, pause)
        }
        JobKind::Faces => {
            return crate::faces::scan(library, &context.store, &context.ai, &context.runtime, callback, cancel, pause)
        }
        JobKind::InstallOcrModel => return crate::ocr::install(&context.ai, &context.runtime, callback, cancel),
        JobKind::Ocr => {
            return crate::ocr::scan(library, &context.store, &context.ai, &context.runtime, callback, cancel, pause)
        }
        _ => {}
    }
    let options = SorterOptions {
        callback,
        cancel: cancel.clone(),
        pause,
        sensitivity: job.sensitivity.clone().unwrap_or_else(|| "normal".into()),
        ..SorterOptions::default()
    };
    let mut sorter = PhotoSorter::with_options(library, options)?;
    let source = job.source.as_deref().map(Path::new);
    let report = match job.kind {
        // Uploads belong to the server: each is removed once its copy in the library is verified.
        JobKind::Import if source.is_some_and(|s| s == crate::uploads::folder(library)) => {
            let report = sorter.process(source.expect("checked"), true, true, false, false)?;
            crate::uploads::tidy(library);
            report
        }
        // A folder of the server's: sources and archives are always kept.
        JobKind::Import => sorter.import(source.ok_or_else(|| anyhow!("missing source"))?, false, false)?,
        JobKind::Simulate => sorter.simulate(source.ok_or_else(|| anyhow!("missing source"))?)?,
        JobKind::Verify => sorter.verify(false)?,
        JobKind::Scan => sorter.scan_library()?,
        JobKind::InstallModel | JobKind::Index | JobKind::InstallFaceModels | JobKind::Faces
        | JobKind::InstallSensitiveModel | JobKind::Sensitive | JobKind::InstallOcrModel | JobKind::Ocr => {
            unreachable!("handled above")
        }
    };
    drop(sorter);
    if job.kind != JobKind::Simulate {
        // New or removed files appear in the gallery at once.
        Catalog::open(library)?.refresh(None, None, Some(&cancel))?;
    }
    Ok(serde_json::to_string(&report)?)
}
