//! Background jobs: submission, execution with the real engine, live events, priorities, cancel, restart.

mod support;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use cleanroom_api::{Event, Job, JobKind, JobRequest, JobState, LibraryStats};
use cleanroom_server::jobs::Jobs;
use cleanroom_store::Store;
use cleanroom_testkit::*;
use support::*;
use tower::ServiceExt;

async fn call(router: &axum::Router, token: &str, method: &str, uri: &str, body: Option<serde_json::Value>)
              -> (StatusCode, Vec<u8>) {
    let (status, _, body) = send(router, method, uri, Some(token), body).await;
    (status, body)
}

fn import(source: &std::path::Path, priority: i64) -> JobRequest {
    JobRequest { kind: JobKind::Import, source: Some(source.display().to_string()), sensitivity: None, priority }
}

async fn wait_final(jobs: &Jobs, id: i64) -> Job {
    for _ in 0..600 {
        let job = jobs.get(id).await.unwrap().unwrap();
        if job.state.is_final() {
            return job;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("job {id} did not finish");
}

#[tokio::test]
async fn import_job_runs_end_to_end_over_http() {
    let env = Env::new();
    save(&scene(1), &env.source.join("a.jpg"));
    save(&scene(2), &env.source.join("b.png"));
    let state = Arc::new(cleanroom_server::open_with_models(&env.library, None, env.library.join(".cleanroom").join("test-models")).await.unwrap());
    let mut events = state.jobs.subscribe();
    let router = cleanroom_server::router(state.clone());
    let token = owner_token(&router, &state).await;

    let request = serde_json::json!({"kind": "import", "source": env.source.display().to_string()});
    let (status, body) = call(&router, &token, "POST", "/api/v1/jobs", Some(request)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{}", String::from_utf8_lossy(&body));
    let job: Job = serde_json::from_slice(&body).unwrap();
    assert_eq!(job.state, JobState::Queued);

    let done = wait_final(&state.jobs, job.id).await;
    assert_eq!(done.state, JobState::Done, "{:?}", done.error);
    let report: serde_json::Value = serde_json::from_str(done.report.as_deref().unwrap()).unwrap();
    assert_eq!(report["unique"], 2, "{report:#}");
    assert!(done.started.is_some() && done.finished.is_some());

    // The gallery was refreshed: the new photos are listed at once.
    let (_, body) = call(&router, &token, "GET", "/api/v1/stats", None).await;
    let stats: LibraryStats = serde_json::from_slice(&body).unwrap();
    assert_eq!(stats.media, 2);

    // Clients saw the whole life of the job, in order.
    let mut seen = Vec::new();
    while let Ok(Ok(event)) = tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
        seen.push(match event {
            Event::Job { job } => job.state.as_str().to_string(),
            Event::Progress { .. } => "progress".into(),
            Event::LibraryChanged => "library_changed".into(),
        });
    }
    seen.dedup();
    assert_eq!(seen.first().map(String::as_str), Some("queued"), "{seen:?}");
    assert_eq!(seen.get(1).map(String::as_str), Some("running"), "{seen:?}");
    assert!(seen.contains(&"progress".to_string()), "{seen:?}");
    assert_eq!(&seen[seen.len() - 2..], ["done", "library_changed"], "{seen:?}");

    let (status, body) = call(&router, &token, "GET", "/api/v1/jobs", None).await;
    assert_eq!(status, StatusCode::OK);
    let list: Vec<Job> = serde_json::from_slice(&body).unwrap();
    assert_eq!(list[0].id, job.id);
}

#[tokio::test]
async fn invalid_requests_are_refused() {
    let env = Env::new();
    let (state, router) = app(&env.library).await;
    let token = owner_token(&router, &state).await;
    for request in [
        serde_json::json!({"kind": "import"}),
        serde_json::json!({"kind": "import", "source": "relative/folder"}),
        serde_json::json!({"kind": "import", "source": "/no/such/folder"}),
        serde_json::json!({"kind": "verify", "sensitivity": "extreme"}),
    ] {
        let (status, body) = call(&router, &token, "POST", "/api/v1/jobs", Some(request.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{request} {}", String::from_utf8_lossy(&body));
    }
    let (status, _) = call(&router, &token, "POST", "/api/v1/jobs", Some(serde_json::json!({"kind": "erase"}))).await;
    assert!(status.is_client_error(), "unknown kinds are refused");
    let (status, _) = call(&router, &token, "GET", "/api/v1/jobs/999", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(&router, &token, "POST", "/api/v1/jobs/999/pause", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn queued_jobs_run_by_priority_and_can_be_cancelled() {
    let env = Env::new();
    for index in 0..40 {
        save(&scene(100 + index), &env.source.join(format!("p{index}.png")));
    }
    let state = cleanroom_server::open_with_models(&env.library, None, env.library.join(".cleanroom").join("test-models")).await.unwrap();
    let jobs = state.jobs.clone();
    let mut events = jobs.subscribe();
    let first = jobs.submit(import(&env.source, 0)).await.unwrap();
    // Wait until the first job runs, so that the others are really queued behind it.
    let mut started = Vec::new();
    while started.is_empty() {
        if let Event::Job { job } = events.recv().await.unwrap() {
            if job.state == JobState::Running {
                started.push(job.id);
            }
        }
    }
    let low = jobs.submit(JobRequest { kind: JobKind::Verify, source: None, sensitivity: None, priority: 0 }).await.unwrap();
    let doomed = jobs.submit(JobRequest { kind: JobKind::Verify, source: None, sensitivity: None, priority: 5 }).await.unwrap();
    let high = jobs.submit(JobRequest { kind: JobKind::Verify, source: None, sensitivity: None, priority: 9 }).await.unwrap();

    let cancelled = jobs.cancel(doomed.id).await.unwrap().unwrap();
    assert_eq!(cancelled.state, JobState::Cancelled);
    for job in [&first, &low, &high] {
        assert_eq!(wait_final(&jobs, job.id).await.state, JobState::Done);
    }

    while let Ok(Ok(event)) = tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
        if let Event::Job { job } = event {
            if job.state == JobState::Running {
                started.push(job.id);
            }
        }
    }
    assert_eq!(started, [first.id, high.id, low.id], "higher priority first; the cancelled job never ran");
}

#[tokio::test]
async fn jobs_left_running_by_a_previous_run_are_marked_interrupted() {
    let env = Env::new();
    let state = cleanroom_server::open_with_models(&env.library, None, env.library.join(".cleanroom").join("test-models")).await.unwrap();
    let store: Store = state.store.clone();
    let job = store.create_job(&import(&env.source, 0), "2026-01-01T00:00:00").await.unwrap();
    store.update_job(job.id, JobState::Running, Some("2026-01-01T00:00:01"), None, None, None).await.unwrap();

    let restarted = Jobs::start(env.library.clone(), store.clone(), std::sync::Arc::new(cleanroom_server::ai::Ai::new(env.path().join("models")))).await.unwrap();
    let job = restarted.get(job.id).await.unwrap().unwrap();
    assert_eq!(job.state, JobState::Interrupted);
    assert!(job.finished.is_some());
}

#[tokio::test]
async fn events_endpoint_is_a_server_sent_event_stream() {
    let env = Env::new();
    let (state, router) = app(&env.library).await;
    let token = owner_token(&router, &state).await;
    let request = Request::get("/api/v1/events").header("authorization", format!("Bearer {token}"));
    let response = router.oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
}
