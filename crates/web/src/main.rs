//! Cleanroom web dashboard: sign-in, live library and job status, and the gallery.
//!
//! The session lives in an HttpOnly cookie set by the server: this code never sees a token. Every request carries
//! the `X-Cleanroom-Web` header, which the server requires for changes made with the cookie (cross-site requests
//! cannot add it).

use std::collections::HashMap;

use cleanroom_api::{
    AiStatus, Album, ApiError, AuditEntry, FaceStatus, LabelCount, MediaDetails, Person, SearchResults, SensitiveStatus, OcrStatus, EventSuggestion, DeviceInfo, DuplicatePair, Scope, Storage, UserInfo, Event, Job, JobKind, JobRequest, JobState, LibraryStats, MediaItem, MediaPage, Me, Place, Progress, Share,
    SharedAlbum,
};
use gloo_net::http::{Request, Response};
use leptos::prelude::*;
use leptos::task::spawn_local;
use serde::de::DeserializeOwned;
use serde::Serialize;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

const WEB_HEADER: &str = "x-cleanroom-web";

fn main() {
    console_error_panic_hook::set_once();
    leptos::mount::mount_to_body(App);
}

// --------------------------------------------------------------------------- API calls

async fn failure(response: Response) -> String {
    let status = response.status();
    match response.json::<ApiError>().await {
        Ok(error) => error.error,
        Err(_) => format!("Request failed ({status})"),
    }
}

async fn get<T: DeserializeOwned>(url: &str) -> Result<T, String> {
    let response = Request::get(url).header(WEB_HEADER, "1").send().await.map_err(|e| e.to_string())?;
    if !response.ok() {
        return Err(failure(response).await);
    }
    response.json().await.map_err(|e| e.to_string())
}

async fn post<B: Serialize, T: DeserializeOwned>(url: &str, body: &B) -> Result<T, String> {
    let request = Request::post(url).header(WEB_HEADER, "1").json(body).map_err(|e| e.to_string())?;
    let response = request.send().await.map_err(|e| e.to_string())?;
    if !response.ok() {
        return Err(failure(response).await);
    }
    response.json().await.map_err(|e| e.to_string())
}

/// A change whose answer has no body (204).
async fn send_json<B: Serialize>(request: gloo_net::http::RequestBuilder, body: &B) -> Result<(), String> {
    let response = request.header(WEB_HEADER, "1").json(body).map_err(|e| e.to_string())?.send().await
        .map_err(|e| e.to_string())?;
    if response.ok() { Ok(()) } else { Err(failure(response).await) }
}

async fn delete(url: &str) -> Result<(), String> {
    let response = Request::delete(url).header(WEB_HEADER, "1").send().await.map_err(|e| e.to_string())?;
    if response.ok() { Ok(()) } else { Err(failure(response).await) }
}

async fn post_empty(url: &str) -> Result<(), String> {
    let response = Request::post(url).header(WEB_HEADER, "1").send().await.map_err(|e| e.to_string())?;
    if response.ok() { Ok(()) } else { Err(failure(response).await) }
}

/// A size for people: 812 KB, 3.4 MB, 120.5 GB.
fn human_size(bytes: i64) -> String {
    let bytes = bytes.max(0) as f64;
    match bytes {
        b if b >= 1e12 => format!("{:.2} TB", b / 1e12),
        b if b >= 1e9 => format!("{:.1} GB", b / 1e9),
        b if b >= 1e6 => format!("{:.1} MB", b / 1e6),
        b if b >= 1e3 => format!("{:.0} KB", b / 1e3),
        b => format!("{b} B"),
    }
}

// --------------------------------------------------------------------------- app

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Dashboard,
    Gallery,
    Albums,
    People,
    Map,
    Filters,
    Review,
    Storage,
    Admin,
}

#[component]
fn App() -> impl IntoView {
    // A share link (/s/<token>) opens the public view of one album, without signing in.
    let path = web_sys::window().and_then(|w| w.location().pathname().ok()).unwrap_or_default();
    if let Some(token) = path.strip_prefix("/s/").filter(|t| !t.is_empty()) {
        return view! { <SharedView token=token.to_string() /> }.into_any();
    }
    let me = RwSignal::new(None::<Me>);
    let checked = RwSignal::new(false);
    // A library kept in a locked vault: only the unlock page, until the vault is mounted.
    let sealed = RwSignal::new(None::<VaultStatus>);
    spawn_local(async move {
        if let Ok(status) = get::<VaultStatus>("/api/v1/vault/status").await {
            if status.locked {
                sealed.set(Some(status));
                checked.set(true);
                return;
            }
        }
        if let Ok(user) = get::<Me>("/api/v1/auth/me").await {
            me.set(Some(user));
        }
        checked.set(true);
    });
    view! {
        <Show when=move || checked.get() fallback=|| view! { <p class="muted" style="padding:2rem">"Loading…"</p> }>
            {move || match sealed.get() {
                Some(status) => view! { <VaultUnlock status=status /> }.into_any(),
                None => view! {
                    <Show when=move || me.get().is_some() fallback=move || view! { <Login me=me /> }>
                        <Shell me=me />
                    </Show>
                }.into_any(),
            }}
        </Show>
    }
    .into_any()
}

#[component]
fn Login(me: RwSignal<Option<Me>>) -> impl IntoView {
    let (username, set_username) = signal(String::new());
    let (password, set_password) = signal(String::new());
    let (code, set_code) = signal(String::new());
    let need_code = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let submit = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let totp = need_code.get_untracked().then(|| code.get_untracked());
            let body = serde_json::json!({"username": username.get_untracked(), "password": password.get_untracked(),
                                          "totp": totp});
            match post::<_, serde_json::Value>("/api/v1/auth/login", &body).await {
                Ok(_) => match get::<Me>("/api/v1/auth/me").await {
                    Ok(user) => me.set(Some(user)),
                    Err(message) => error.set(Some(message)),
                },
                Err(message) if message.contains("Two-factor code required") => need_code.set(true),
                Err(message) => error.set(Some(message)),
            }
            busy.set(false);
        });
    };
    view! {
        <main>
            <form class="card login" on:submit=submit>
                <h1>"Sign in to " <span style="color:var(--accent)">"Cleanroom"</span></h1>
                <label for="username">"Username"</label>
                <input id="username" autocomplete="username" required
                       prop:value=username on:input=move |ev| set_username.set(event_target_value(&ev)) />
                <label for="password">"Password"</label>
                <input id="password" type="password" autocomplete="current-password" required
                       prop:value=password on:input=move |ev| set_password.set(event_target_value(&ev)) />
                <Show when=move || need_code.get()>
                    <label for="code">"Two-factor code"</label>
                    <input id="code" inputmode="numeric" autocomplete="one-time-code" maxlength="6" required
                           prop:value=code on:input=move |ev| set_code.set(event_target_value(&ev)) />
                </Show>
                <button type="submit" disabled=move || busy.get()>"Sign in"</button>
                {move || error.get().map(|message| view! { <p class="error" role="alert">{message}</p> })}
            </form>
        </main>
    }
}

#[component]
fn Shell(me: RwSignal<Option<Me>>) -> impl IntoView {
    let page = RwSignal::new(Page::Dashboard);
    let viewer: ViewerState = RwSignal::new(None);
    provide_context(viewer);
    let blur = Blur { blurred: RwSignal::new(Default::default()), revealed: RwSignal::new(Default::default()) };
    blur.reload();
    provide_context(blur);
    let sign_out = move |_| {
        spawn_local(async move {
            let _ = post_empty("/api/v1/auth/logout").await;
            me.set(None);
        });
    };
    let tab = move |target: Page, label: &'static str| {
        view! {
            <button class:active=move || page.get() == target on:click=move |_| page.set(target)
                    aria-current=move || (page.get() == target).then_some("page")>{label}</button>
        }
    };
    view! {
        <header>
            <div class="brand">"clean"<span>"room"</span></div>
            <nav>{tab(Page::Dashboard, "Dashboard")}{tab(Page::Gallery, "Gallery")}{tab(Page::Albums, "Albums")}{tab(Page::People, "People")}{tab(Page::Map, "Map")}{tab(Page::Filters, "Filters")}{tab(Page::Review, "Review")}{tab(Page::Storage, "Storage")}
                {move || me.get().is_some_and(|m| m.scopes.contains(&Scope::Admin)).then(|| tab(Page::Admin, "Admin"))}</nav>
            <span class="muted">{move || me.get().map(|m| m.user.username).unwrap_or_default()}</span>
            <button class="secondary" on:click=sign_out>"Sign out"</button>
        </header>
        <main>
            {move || match page.get() {
                Page::Dashboard => view! { <Dashboard /> }.into_any(),
                Page::Gallery => view! { <Gallery /> }.into_any(),
                Page::Albums => view! { <Albums /> }.into_any(),
                Page::People => view! { <People /> }.into_any(),
                Page::Map => view! { <MapPage /> }.into_any(),
                Page::Filters => view! { <Filters /> }.into_any(),
                Page::Review => view! { <Review /> }.into_any(),
                Page::Storage => view! { <StoragePage /> }.into_any(),
                Page::Admin => view! { <Admin /> }.into_any(),
            }}
        </main>
        <Show when=move || viewer.get().is_some()>
            <Viewer />
        </Show>
    }
}

// --------------------------------------------------------------------------- dashboard

#[component]
fn Dashboard() -> impl IntoView {
    let stats = RwSignal::new(None::<LibraryStats>);
    let ai = RwSignal::new(None::<AiStatus>);
    let faces = RwSignal::new(None::<FaceStatus>);
    let sensitive = RwSignal::new(None::<SensitiveStatus>);
    let ocr = RwSignal::new(None::<OcrStatus>);
    let jobs = RwSignal::new(Vec::<Job>::new());
    let progress = RwSignal::new(HashMap::<i64, Progress>::new());
    let live = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let reload = move || {
        spawn_local(async move {
            match get::<LibraryStats>("/api/v1/stats").await {
                Ok(value) => stats.set(Some(value)),
                Err(message) => error.set(Some(message)),
            }
            if let Ok(list) = get::<Vec<Job>>("/api/v1/jobs?limit=20").await {
                jobs.set(list);
            }
            if let Ok(status) = get::<AiStatus>("/api/v1/ai").await {
                ai.set(Some(status));
            }
            if let Ok(status) = get::<FaceStatus>("/api/v1/faces").await {
                faces.set(Some(status));
            }
            if let Ok(status) = get::<SensitiveStatus>("/api/v1/sensitive/status").await {
                sensitive.set(Some(status));
            }
            if let Ok(status) = get::<OcrStatus>("/api/v1/ocr/status").await {
                ocr.set(Some(status));
            }
        });
    };
    reload();

    // Live updates: job states, progress, library changes.
    if let Ok(source) = web_sys::EventSource::new("/api/v1/events") {
        let on_message = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |message: web_sys::MessageEvent| {
            let Some(text) = message.data().as_string() else { return };
            match serde_json::from_str::<Event>(&text) {
                Ok(Event::Job { job }) => jobs.update(|list| match list.iter_mut().find(|j| j.id == job.id) {
                    Some(existing) => *existing = job,
                    None => list.insert(0, job),
                }),
                Ok(Event::Progress { id, progress: value }) => progress.update(|map| {
                    map.insert(id, value);
                }),
                Ok(Event::LibraryChanged) => reload(),
                Err(_) => {}
            }
        });
        source.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        on_message.forget();
        let on_open = Closure::<dyn FnMut()>::new(move || live.set(true));
        source.set_onopen(Some(on_open.as_ref().unchecked_ref()));
        on_open.forget();
        let on_error = Closure::<dyn FnMut()>::new(move || live.set(false));
        source.set_onerror(Some(on_error.as_ref().unchecked_ref()));
        on_error.forget();
        let source = send_wrapper::SendWrapper::new(source);
        on_cleanup(move || source.close());
    }

    let (folder, set_folder) = signal(String::new());
    let start = move |kind: JobKind| {
        let source = (kind == JobKind::Import).then(|| folder.get_untracked());
        spawn_local(async move {
            let request = JobRequest { kind, source, sensitivity: None, priority: 0 };
            if let Err(message) = post::<_, Job>("/api/v1/jobs", &request).await {
                error.set(Some(message));
            }
        });
    };
    let cancel = move |id: i64| spawn_local(async move {
        if let Err(message) = post_empty(&format!("/api/v1/jobs/{id}/cancel")).await {
            error.set(Some(message));
        }
    });

    view! {
        <h1>"Library"</h1>
        {move || stats.get().map(|s| view! {
            <div class="stats">
                <div class="card stat"><strong>{s.media}</strong><span>"items"</span></div>
                <div class="card stat"><strong>{s.images}</strong><span>"photos"</span></div>
                <div class="card stat"><strong>{s.videos}</strong><span>"videos"</span></div>
                <div class="card stat"><strong>{human_size(s.bytes)}</strong><span>"on disk"</span></div>
                <div class="card stat"><strong>{s.undated}</strong><span>"undated"</span></div>
                <div class="card stat"><strong>{s.pending_review}</strong><span>"pairs to review"</span></div>
            </div>
        })}
        <h2>"Start a job"</h2>
        <div class="card row">
            <div>
                <label for="folder">"Folder on the server to import (sources are kept)"</label>
                <input id="folder" placeholder="/photos/to-sort" prop:value=folder
                       on:input=move |ev| set_folder.set(event_target_value(&ev)) />
            </div>
            <button on:click=move |_| start(JobKind::Import) disabled=move || folder.get().trim().is_empty()>"Import"</button>
            <button class="secondary" on:click=move |_| start(JobKind::Verify)>"Check integrity"</button>
            <button class="secondary" on:click=move |_| start(JobKind::Scan)>"Find near-duplicates"</button>
        </div>
        {move || ai.get().map(|status| view! {
            <h2>"AI search"</h2>
            <div class="card row">
                {if !status.available {
                    view! { <p class="muted">"This server was built without the AI runtime."</p> }.into_any()
                } else if !status.installed {
                    view! {
                        <p>{format!("Search your photos by what they show, in any language, with {} running on this \
                                     server. The model is downloaded once ({}) and checked before use.",
                                    status.label, human_size(status.size as i64))}<br />
                           <span class="muted">{status.licence.clone()}</span></p>
                        <button on:click=move |_| start(JobKind::InstallModel)>"Install the search model"</button>
                    }.into_any()
                } else {
                    let complete = status.indexed >= status.images;
                    view! {
                        <p>{format!("{} of {} photos indexed.", status.indexed, status.images)}<br />
                           <span class="muted">{status.label.clone()}</span></p>
                        <button disabled=complete on:click=move |_| start(JobKind::Index)>"Index new photos"</button>
                    }.into_any()
                }}
            </div>
        })}
        {move || sensitive.get().filter(|status| status.available).map(|status| view! {
            <h2>"Sensitive pictures"</h2>
            <div class="card row">
                {if !status.installed {
                    view! {
                        <p>{format!("Find sexual or explicit pictures with {} ({}), on this server, to blur them or \
                                     send them to an album (see Filters).", status.label, human_size(status.size as i64))}<br />
                           <span class="muted">{status.licence.clone()}</span></p>
                        <button on:click=move |_| start(JobKind::InstallSensitiveModel)>"Install the detector"</button>
                    }.into_any()
                } else {
                    let complete = status.scanned >= status.images;
                    view! {
                        <p>{format!("{} of {} photos checked; {} sensitive.", status.scanned, status.images, status.sensitive)}</p>
                        <button disabled=complete on:click=move |_| start(JobKind::Sensitive)>"Check photos"</button>
                    }.into_any()
                }}
            </div>
        })}
        {move || ocr.get().filter(|status| status.available).map(|status| view! {
            <h2>"Text in photos"</h2>
            <div class="card row">
                {if !status.installed {
                    view! {
                        <p>{format!("Read the text photos show (signs, screenshots, receipts, documents) with {} ({}), \
                                     on this server, then find them with ocr:\"word\" in the gallery's search.",
                                    status.label, human_size(status.size as i64))}<br />
                           <span class="muted">{status.licence.clone()}</span></p>
                        <button on:click=move |_| start(JobKind::InstallOcrModel)>"Install text recognition"</button>
                    }.into_any()
                } else {
                    let complete = status.read >= status.images;
                    view! {
                        <p>{format!("{} of {} photos read; {} show text. Search them with ocr:\"word\".",
                                    status.read, status.images, status.with_text)}</p>
                        <button disabled=complete on:click=move |_| start(JobKind::Ocr)>"Read new photos"</button>
                    }.into_any()
                }}
            </div>
        })}
        {move || faces.get().filter(|status| status.available).map(|status| view! {
            <h2>"Faces"</h2>
            <div class="card row">
                {if !status.installed {
                    view! {
                        <p>{format!("Recognise the people in your photos with {}, on this server ({}). Faces are \
                                     biometric data: they never leave the server and an administrator can erase them \
                                     all at any time.", status.label, human_size(status.size as i64))}<br />
                           <span class="muted">{status.licence.clone()}</span></p>
                        <button on:click=move |_| start(JobKind::InstallFaceModels)>"Install the face models"</button>
                    }.into_any()
                } else {
                    let complete = status.scanned >= status.images;
                    view! {
                        <p>{format!("{} of {} photos scanned; {} people.", status.scanned, status.images, status.people)}</p>
                        <button disabled=complete on:click=move |_| start(JobKind::Faces)>"Look for faces"</button>
                        <button class="secondary" on:click=move |_| spawn_local(async move {
                            match delete("/api/v1/faces").await {
                                Ok(()) => reload(),
                                Err(message) => error.set(Some(message)),
                            }
                        })>"Erase all face data"</button>
                    }.into_any()
                }}
            </div>
        })}
        {move || error.get().map(|message| view! { <p class="error" role="alert">{message}</p> })}
        <h2><span class:live=move || live.get()>"Jobs"</span></h2>
        <div class="card">
            <table>
                <thead><tr><th>"#"</th><th>"Job"</th><th>"State"</th><th>"Progress"</th><th></th></tr></thead>
                <tbody>
                    {move || jobs.get().into_iter().map(|job| {
                        let id = job.id;
                        let state = format!("{:?}", job.state).to_lowercase();
                        let active = matches!(job.state, JobState::Queued | JobState::Running | JobState::Paused);
                        let detail = progress.get().get(&id).cloned();
                        view! {
                            <tr>
                                <td>{id}</td>
                                <td>{format!("{:?}", job.kind)} " " <span class="muted">{job.source.unwrap_or_default()}</span></td>
                                <td><span class=format!("state {state}")>{state.clone()}</span></td>
                                <td>{match (active, detail) {
                                    (true, Some(p)) if p.total > 0 => view! {
                                        <progress max=p.total value=p.current></progress>
                                        <span class="muted">{p.message}</span>
                                    }.into_any(),
                                    _ => view! { <span class="muted">{job.error.unwrap_or_default()}</span> }.into_any(),
                                }}</td>
                                <td>{active.then(|| view! {
                                    <button class="secondary" on:click=move |_| cancel(id)>"Cancel"</button>
                                })}</td>
                            </tr>
                        }
                    }).collect_view()}
                </tbody>
            </table>
        </div>
    }
}

// --------------------------------------------------------------------------- gallery

#[component]
fn Gallery() -> impl IntoView {
    let viewer = use_viewer();
    let blur = use_blur();
    let items = RwSignal::new(Vec::<MediaItem>::new());
    let total = RwSignal::new(0i64);
    let error = RwSignal::new(None::<String>);
    // Search results replace the timeline while they are shown: (title, results).
    let found = RwSignal::new(None::<(String, SearchResults)>);
    let (query, set_query) = signal(String::new());
    let show = move |title: String, url: String| spawn_local(async move {
        match get::<SearchResults>(&url).await {
            Ok(results) => {
                error.set(None);
                found.set(Some((title, results)));
            }
            Err(message) => error.set(Some(message)),
        }
    });
    let search = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        let text = query.get_untracked();
        if !text.trim().is_empty() {
            show(format!("“{}”", text.trim()), format!("/api/v1/search?q={}&limit=120", query_encode(text.trim())));
        }
    };
    let similar = move |path: String| {
        show("More like this".into(), format!("/api/v1/similar?path={}&limit=120", query_encode(&path)));
    };
    // Content filters, when the search model is ready (otherwise the row stays hidden).
    let labels = RwSignal::new(Vec::<LabelCount>::new());
    spawn_local(async move {
        if let Ok(list) = get::<Vec<LabelCount>>("/api/v1/labels").await {
            labels.set(list.into_iter().filter(|l| l.count > 0).collect());
        }
    });
    let album_made = RwSignal::new(None::<String>);
    let make_album = move |_| {
        let Some((title, results)) = found.get_untracked() else { return };
        let name = title.trim_matches(|c| c == '“' || c == '”').to_string();
        let paths: Vec<String> = results.hits.iter().map(|h| h.item.path.clone()).collect();
        spawn_local(async move {
            let made = async {
                let album = post::<_, Album>("/api/v1/albums", &serde_json::json!({"name": name})).await?;
                post::<_, Album>(&format!("/api/v1/albums/{}/items", album.id), &serde_json::json!({"paths": paths})).await
            }.await;
            match made {
                Ok(album) => album_made.set(Some(format!("Album “{}” created ({} photos).", album.name, album.count))),
                Err(message) => error.set(Some(message)),
            }
        });
    };
    let load = move || {
        let offset = items.get_untracked().len();
        spawn_local(async move {
            match get::<MediaPage>(&format!("/api/v1/media?offset={offset}&limit=120")).await {
                Ok(page) => {
                    total.set(page.total);
                    items.update(|list| list.extend(page.items));
                }
                Err(message) => error.set(Some(message)),
            }
        });
    };
    load();
    view! {
        <h1>"Gallery " <span class="muted">{move || format!("({})", total.get())}</span></h1>
        <form class="card row" role="search" on:submit=search>
            <div>
                <label for="search">"Search by what photos show, in any language, or by the text in them: ocr:\"word\""</label>
                <input id="search" type="search" placeholder="a cat on a sofa, snow in the mountains, ocr:\"bakery\"…" prop:value=query
                       on:input=move |ev| set_query.set(event_target_value(&ev)) />
            </div>
            <button type="submit">"Search"</button>
            <Show when=move || found.get().is_some()>
                <button type="button" class="secondary" on:click=move |_| { found.set(None); set_query.set(String::new()); }>"Back to all photos"</button>
            </Show>
        </form>
        <Show when=move || !labels.get().is_empty()>
            <div class="row" style="flex-wrap:wrap;gap:.4rem;margin:.6rem 0" role="group" aria-label="Content filters">
                {move || labels.get().into_iter().map(|label| {
                    let (id, name) = (label.id.clone(), label.name.clone());
                    view! {
                        <button class="secondary" on:click=move |_| {
                            album_made.set(None);
                            show(name.clone(), format!("/api/v1/labels/{id}?limit=200"));
                        }>{format!("{} ({})", label.name, label.count)}</button>
                    }
                }).collect_view()}
            </div>
        </Show>
        {move || error.get().map(|message| view! { <p class="error" role="alert">{message}</p> })}
        {move || album_made.get().map(|message| view! { <p class="card" role="status">{message}</p> })}
        {move || found.get().map(|(title, results)| view! {
            <h2>{title} " " <span class="muted">{
                if results.indexed < results.images {
                    format!("({} results; {} of {} photos indexed so far)", results.hits.len(), results.indexed, results.images)
                } else {
                    format!("({} results)", results.hits.len())
                }
            }</span></h2>
            <p><button class="secondary" on:click=make_album>"Make an album of these photos"</button></p>
            <div class="grid">
                {results.hits.into_iter().enumerate().map(|(index, hit)| {
                    let path = hit.item.path.clone();
                    let (shown, veiled) = (hit.item.path.clone(), hit.item.path.clone());
                    let open = move |_| {
                        if blur.hidden(&veiled) {
                            return blur.reveal(&veiled);
                        }
                        let list = found.get_untracked().map(|(_, r)| r.hits.into_iter().map(|h| h.item).collect()).unwrap_or_default();
                        viewer.set(Some((list, index)));
                    };
                    let hint = hit.item.path.clone();
                    view! {
                        <figure>
                            <img src=move || blur.thumbnail(&shown) alt="" loading="lazy" style="cursor:zoom-in"
                                 title=move || blur.hint(&hint) on:click=open />
                            <figcaption>{hit.item.date.clone().unwrap_or_else(|| "Unknown date".into())}
                                " " <button class="secondary" on:click=move |_| similar(path.clone())>"Similar"</button></figcaption>
                        </figure>
                    }
                }).collect_view()}
            </div>
        })}
        <div class="grid" style:display=move || if found.get().is_some() { "none" } else { "" }>
            {move || items.get().into_iter().enumerate().map(|(index, item)| {
                let src = format!("/api/v1/thumbnail?path={}", query_encode(&item.path));
                let name = item.path.rsplit('/').next().unwrap_or_default().to_string();
                let caption = item.date.clone().unwrap_or_else(|| "Unknown date".into());
                let path = item.path.clone();
                let (shown, veiled, hint) = (item.path.clone(), item.path.clone(), item.path.clone());
                let _ = src;
                view! {
                    <figure>
                        <img src=move || blur.thumbnail(&shown) alt=name.clone() loading="lazy" style="cursor:zoom-in"
                             title=move || blur.hint(&hint)
                             on:click=move |_| if blur.hidden(&veiled) { blur.reveal(&veiled) } else { viewer.set(Some((items.get_untracked(), index))) } />
                        <figcaption title=name>{caption}
                            " " <button class="secondary" on:click=move |_| similar(path.clone())>"Similar"</button></figcaption>
                    </figure>
                }
            }).collect_view()}
        </div>
        <Show when=move || found.get().is_none() && (items.get().len() as i64) < total.get()>
            <p style="text-align:center"><button class="secondary" on:click=move |_| load()>"Load more"</button></p>
        </Show>
    }
}

/// Percent-encodes a library path for a query string.
fn query_encode(value: &str) -> String {
    value.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect()
}

// --------------------------------------------------------------------------- albums

#[component]
fn Albums() -> impl IntoView {
    let albums = RwSignal::new(Vec::<Album>::new());
    let order = RwSignal::new("name".to_string());
    let open = RwSignal::new(None::<Album>);
    let error = RwSignal::new(None::<String>);
    let (name, set_name) = signal(String::new());
    let load = move || {
        let order = order.get_untracked();
        spawn_local(async move {
            match get::<Vec<Album>>(&format!("/api/v1/albums?order={order}")).await {
                Ok(list) => albums.set(list),
                Err(message) => error.set(Some(message)),
            }
        });
    };
    load();
    let create = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        let body = serde_json::json!({"name": name.get_untracked()});
        spawn_local(async move {
            match post::<_, Album>("/api/v1/albums", &body).await {
                Ok(_) => {
                    set_name.set(String::new());
                    load();
                }
                Err(message) => error.set(Some(message)),
            }
        });
    };
    // A locked album asks for its password first.
    let asking = RwSignal::new(None::<Album>);
    let (secret, set_secret) = signal(String::new());
    let try_open = move |album: Album| {
        if !album.locked {
            return open.set(Some(album));
        }
        spawn_local(async move {
            match get::<MediaPage>(&format!("/api/v1/albums/{}/items?limit=1", album.id)).await {
                Ok(_) => open.set(Some(album)),
                Err(_) => {
                    set_secret.set(String::new());
                    asking.set(Some(album));
                }
            }
        });
    };
    let unlock = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        let Some(album) = asking.get_untracked() else { return };
        let body = serde_json::json!({"password": secret.get_untracked()});
        spawn_local(async move {
            match send_json(Request::post(&format!("/api/v1/albums/{}/unlock", album.id)), &body).await {
                Ok(()) => {
                    asking.set(None);
                    error.set(None);
                    let opened = get::<Album>(&format!("/api/v1/albums/{}", album.id)).await.unwrap_or(album);
                    open.set(Some(opened));
                }
                Err(message) => error.set(Some(message)),
            }
        });
    };
    view! {
        <Show when=move || open.get().is_none() fallback=move || view! {
            <AlbumView album=open.get().unwrap() back=move || { open.set(None); load(); } />
        }>
            <h1>"Albums"</h1>
            {move || asking.get().map(|album| view! {
                <form class="card row" on:submit=unlock>
                    <div>
                        <label for="album-secret">{format!("“{}” is locked: its password", album.name)}</label>
                        <input id="album-secret" type="password" required autocomplete="off" prop:value=secret
                               on:input=move |ev| set_secret.set(event_target_value(&ev)) />
                    </div>
                    <button type="submit">"Unlock"</button>
                    <button type="button" class="secondary" on:click=move |_| asking.set(None)>"Cancel"</button>
                </form>
            })}
            <form class="card row" on:submit=create>
                <div>
                    <label for="album-name">"New album"</label>
                    <input id="album-name" required prop:value=name on:input=move |ev| set_name.set(event_target_value(&ev)) />
                </div>
                <button type="submit">"Create"</button>
                <div style="flex:0;min-width:180px">
                    <label for="album-order">"Order"</label>
                    <select id="album-order" on:change=move |ev| { order.set(event_target_value(&ev)); load(); }>
                        <option value="name">"Name"</option>
                        <option value="newest">"Newest"</option>
                        <option value="oldest">"Oldest"</option>
                        <option value="count">"Largest"</option>
                        <option value="manual">"Manual"</option>
                    </select>
                </div>
            </form>
            {move || error.get().map(|message| view! { <p class="error" role="alert">{message}</p> })}
            <EventSuggestions on_accept=load />
            <div class="grid" style="margin-top:1rem">
                {move || albums.get().into_iter().map(|album| {
                    let cover = album.cover.clone().map(|c| format!("/api/v1/thumbnail?path={}", query_encode(&c)));
                    let label = match album.kind.as_str() {
                        "smart" => format!("{} items · smart", album.count),
                        "event" => format!("{} items · event", album.count),
                        _ => format!("{} items", album.count),
                    };
                    let label = if album.locked { format!("🔒 {label}") } else { label };
                    let chosen = album.clone();
                    view! {
                        <figure style="cursor:pointer" on:click=move |_| try_open(chosen.clone())>
                            {match cover {
                                Some(src) => view! { <img src=src alt="" loading="lazy" /> }.into_any(),
                                None => view! { <div style="aspect-ratio:4/3;background:var(--line)"></div> }.into_any(),
                            }}
                            <figcaption><strong>{album.name.clone()}</strong>" "<span class="muted">{label}</span></figcaption>
                        </figure>
                    }
                }).collect_view()}
            </div>
        </Show>
    }
}

#[component]
fn AlbumView(album: Album, back: impl Fn() + Clone + Send + Sync + 'static) -> impl IntoView {
    let viewer = use_viewer();
    let blur = use_blur();
    let id = album.id;
    let items = RwSignal::new(Vec::<MediaItem>::new());
    let link = RwSignal::new(None::<String>);
    let error = RwSignal::new(None::<String>);
    spawn_local(async move {
        match get::<MediaPage>(&format!("/api/v1/albums/{id}/items?limit=1000")).await {
            Ok(page) => items.set(page.items),
            Err(message) => error.set(Some(message)),
        }
    });
    let (days, set_days) = signal("7".to_string());
    let (password, set_password) = signal(String::new());
    let share = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        let days: i64 = days.get_untracked().parse().unwrap_or(7);
        let password = Some(password.get_untracked()).filter(|p| !p.is_empty());
        spawn_local(async move {
            match post::<_, Share>(&format!("/api/v1/albums/{id}/shares"), &serde_json::json!({"days": days, "password": password})).await {
                Ok(share) => {
                    let origin = web_sys::window().and_then(|w| w.location().origin().ok()).unwrap_or_default();
                    link.set(share.token.map(|t| format!("{origin}/s/{t}")));
                }
                Err(message) => error.set(Some(message)),
            }
        });
    };
    view! {
        <p><button class="secondary" on:click={let back = back.clone(); move |_| back()}>"← Albums"</button></p>
        <h1>{album.name.clone()} " " <span class="muted">{format!("({})", album.count)}</span></h1>
        <AlbumLock id=id locked=album.locked back=back />
        <form class="card row" on:submit=share>
            <div style="flex:0;min-width:120px">
                <label for="share-days">"Share for (days)"</label>
                <input id="share-days" type="number" min="1" max="365" prop:value=days on:input=move |ev| set_days.set(event_target_value(&ev)) />
            </div>
            <div>
                <label for="share-password">"Password (optional)"</label>
                <input id="share-password" type="password" autocomplete="new-password" prop:value=password
                       on:input=move |ev| set_password.set(event_target_value(&ev)) />
            </div>
            <button type="submit">"Create share link"</button>
        </form>
        {move || link.get().map(|url| view! {
            <p class="card">"Share link (shown once): " <a href=url.clone()>{url.clone()}</a></p>
        })}
        {move || error.get().map(|message| view! { <p class="error" role="alert">{message}</p> })}
        <div class="grid" style="margin-top:1rem">
            {move || items.get().into_iter().enumerate().map(|(index, item)| {
                let (shown, veiled, hint) = (item.path.clone(), item.path.clone(), item.path.clone());
                view! {
                <figure>
                    <img src=move || blur.thumbnail(&shown) alt="" loading="lazy" title=move || blur.hint(&hint)
                         style="cursor:zoom-in"
                         on:click=move |_| if blur.hidden(&veiled) { blur.reveal(&veiled) } else { viewer.set(Some((items.get_untracked(), index))) } />
                    <figcaption>{item.date.clone().unwrap_or_else(|| "Unknown date".into())}</figcaption>
                </figure>
            }}).collect_view()}
        </div>
    }
}

// --------------------------------------------------------------------------- public share view

/// Thumbnail of a shared album as a blob: URL, fetched with the share password in a header (an <img> cannot send
/// headers, and a password never goes into a URL).
async fn shared_thumbnail(token: &str, path: &str, password: &str) -> Option<String> {
    let url = format!("/api/v1/shared/{token}/thumbnail?path={}", query_encode(path));
    let response = Request::get(&url).header("x-share-password", password).send().await.ok()?;
    if !response.ok() {
        return None;
    }
    let bytes = response.binary().await.ok()?;
    let array = js_sys::Array::of1(&js_sys::Uint8Array::from(bytes.as_slice()));
    let options = web_sys::BlobPropertyBag::new();
    options.set_type("image/jpeg");
    let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&array, &options).ok()?;
    web_sys::Url::create_object_url_with_blob(&blob).ok()
}

#[component]
fn SharedView(token: String) -> impl IntoView {
    let album = RwSignal::new(None::<SharedAlbum>);
    let images = RwSignal::new(Vec::<(String, String)>::new());
    let need_password = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let (password, set_password) = signal(String::new());
    let load = {
        let token = token.clone();
        move || {
            let token = token.clone();
            let secret = password.get_untracked();
            spawn_local(async move {
                let mut request = Request::get(&format!("/api/v1/shared/{token}"));
                if !secret.is_empty() {
                    request = request.header("x-share-password", &secret);
                }
                let response = match request.send().await {
                    Ok(response) => response,
                    Err(e) => return error.set(Some(e.to_string())),
                };
                if response.status() == 401 {
                    let message = failure(response).await;
                    need_password.set(true);
                    if !secret.is_empty() {
                        error.set(Some(message));
                    }
                    return;
                }
                if !response.ok() {
                    return error.set(Some(failure(response).await));
                }
                let Ok(shared) = response.json::<SharedAlbum>().await else { return };
                need_password.set(false);
                error.set(None);
                let paths: Vec<(String, String)> = shared.items.iter()
                    .map(|m| (m.path.clone(), m.date.clone().unwrap_or_default())).collect();
                album.set(Some(shared));
                for (path, date) in paths {
                    let src = if secret.is_empty() {
                        Some(format!("/api/v1/shared/{token}/thumbnail?path={}", query_encode(&path)))
                    } else {
                        shared_thumbnail(&token, &path, &secret).await
                    };
                    if let Some(src) = src {
                        images.update(|list| list.push((src, date)));
                    }
                }
            });
        }
    };
    load();
    let submit = {
        let load = load.clone();
        move |event: leptos::ev::SubmitEvent| {
            event.prevent_default();
            load();
        }
    };
    view! {
        <header><div class="brand">"clean"<span>"room"</span></div></header>
        <main>
            <Show when=move || need_password.get()>
                <form class="card login" on:submit=submit.clone()>
                    <h1>"This album is protected"</h1>
                    <label for="share-secret">"Password"</label>
                    <input id="share-secret" type="password" required prop:value=password
                           on:input=move |ev| set_password.set(event_target_value(&ev)) />
                    <button type="submit">"Open"</button>
                </form>
            </Show>
            {move || error.get().map(|message| view! { <p class="error" role="alert">{message}</p> })}
            {move || album.get().map(|shared| view! {
                <h1>{shared.name.clone()}</h1>
                <p class="muted">{format!("{} items · shared until {}", shared.items.len(), &shared.expires[..10.min(shared.expires.len())])}</p>
            })}
            <div class="grid">
                {move || images.get().into_iter().map(|(src, date)| view! {
                    <figure><img src=src alt="" /><figcaption>{date}</figcaption></figure>
                }).collect_view()}
            </div>
        </main>
    }
}

// --------------------------------------------------------------------------- duplicate review

fn thumbnail_url(path: &str) -> String {
    format!("/api/v1/thumbnail?path={}", query_encode(path))
}

#[component]
fn Review() -> impl IntoView {
    let pairs = RwSignal::new(None::<Vec<DuplicatePair>>);
    let error = RwSignal::new(None::<String>);
    let load = move || spawn_local(async move {
        match get::<Vec<DuplicatePair>>("/api/v1/duplicates").await {
            Ok(list) => pairs.set(Some(list)),
            Err(message) => error.set(Some(message)),
        }
    });
    load();
    let decide = move |id: i64, action: &'static str| spawn_local(async move {
        let request = Request::post(&format!("/api/v1/duplicates/{id}"));
        match send_json(request, &serde_json::json!({"action": action})).await {
            Ok(()) => pairs.update(|list| if let Some(list) = list { list.retain(|p| p.id != id) }),
            Err(message) => error.set(Some(message)),
        }
    });
    view! {
        <h1>"Review near-duplicates"</h1>
        <p class="muted">"The copy set aside goes to the duplicates folder: nothing is deleted. Run \"Find near-duplicates\" from the dashboard to look for more."</p>
        {move || error.get().map(|message| view! { <p class="error" role="alert">{message}</p> })}
        {move || pairs.get().map(|list| if list.is_empty() {
            view! { <p class="card">"Nothing to review."</p> }.into_any()
        } else {
            list.into_iter().map(|pair| {
                let id = pair.id;
                let side = |path: String, size: u64, dims: (u32, u32), title: &'static str| view! {
                    <figure>
                        <img src=thumbnail_url(&path) alt="" loading="lazy" />
                        <figcaption><strong>{title}</strong>" "{format!("{}×{} · {}", dims.0, dims.1, human_size(size as i64))}<br />
                            <span class="muted">{path}</span></figcaption>
                    </figure>
                };
                view! {
                    <div class="card" style="margin-bottom:1rem">
                        <p><strong>{pair.label.clone()}</strong></p>
                        <div class="grid">
                            {side(pair.keep_path.clone(), pair.keep_size, pair.keep_dims, "Keep")}
                            {side(pair.other_path.clone(), pair.other_size, pair.other_dims, "Set aside")}
                        </div>
                        <div class="row" style="margin-top:.5rem">
                            <button on:click=move |_| decide(id, "confirm")>"Keep the first"</button>
                            <button class="secondary" on:click=move |_| decide(id, "swap")>"Keep the second"</button>
                            <button class="secondary" on:click=move |_| decide(id, "both")>"Not duplicates"</button>
                        </div>
                    </div>
                }
            }).collect_view().into_any()
        })}
    }
}

// --------------------------------------------------------------------------- storage

#[component]
fn StoragePage() -> impl IntoView {
    let storage = RwSignal::new(None::<Storage>);
    let error = RwSignal::new(None::<String>);
    spawn_local(async move {
        match get::<Storage>("/api/v1/storage").await {
            Ok(value) => storage.set(Some(value)),
            Err(message) => error.set(Some(message)),
        }
    });
    let table = |title: &'static str, lines: Vec<cleanroom_api::StorageLine>| {
        let largest = lines.iter().map(|l| l.bytes).max().unwrap_or(1).max(1);
        view! {
            <h2>{title}</h2>
            <div class="card">
                <table>
                    <thead><tr><th></th><th>"Files"</th><th>"Size"</th><th></th></tr></thead>
                    <tbody>
                        {lines.into_iter().map(|line| view! {
                            <tr>
                                <td>{line.label}</td>
                                <td>{line.count}</td>
                                <td>{human_size(line.bytes)}</td>
                                <td style="width:40%"><progress max=largest value=line.bytes></progress></td>
                            </tr>
                        }).collect_view()}
                    </tbody>
                </table>
            </div>
        }
    };
    view! {
        <h1>"Storage"</h1>
        {move || error.get().map(|message| view! { <p class="error" role="alert">{message}</p> })}
        {move || storage.get().map(|s| view! {
            {table("By kind", s.by_kind)}
            {table("By year", s.by_year)}
            {table("By camera", s.by_camera)}
        })}
    }
}

// --------------------------------------------------------------------------- administration

#[component]
fn Admin() -> impl IntoView {
    let users = RwSignal::new(Vec::<UserInfo>::new());
    let devices = RwSignal::new(Vec::<DeviceInfo>::new());
    let audit = RwSignal::new(Vec::<AuditEntry>::new());
    let error = RwSignal::new(None::<String>);
    let load = move || spawn_local(async move {
        let result = async {
            users.set(get("/api/v1/auth/users").await?);
            devices.set(get("/api/v1/auth/devices").await?);
            audit.set(get("/api/v1/auth/audit").await?);
            Ok::<_, String>(())
        }.await;
        if let Err(message) = result {
            error.set(Some(message));
        }
    });
    load();
    let (name, set_name) = signal(String::new());
    let (password, set_password) = signal(String::new());
    let (role, set_role) = signal("member".to_string());
    let create = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        let body = serde_json::json!({"username": name.get_untracked(), "password": password.get_untracked(), "role": role.get_untracked()});
        spawn_local(async move {
            match post::<_, UserInfo>("/api/v1/auth/users", &body).await {
                Ok(_) => {
                    set_name.set(String::new());
                    set_password.set(String::new());
                    error.set(None);
                    load();
                }
                Err(message) => error.set(Some(message)),
            }
        });
    };
    let act = move |url: String| spawn_local(async move {
        match post_empty(&url).await {
            Ok(()) => load(),
            Err(message) => error.set(Some(message)),
        }
    });
    let revoke = move |id: i64| spawn_local(async move {
        match delete(&format!("/api/v1/auth/devices/{id}")).await {
            Ok(()) => load(),
            Err(message) => error.set(Some(message)),
        }
    });
    let who = move |id: Option<i64>| id.and_then(|id| users.get().into_iter().find(|u| u.user.id == id)).map(|u| u.user.username)
        .unwrap_or_else(|| "—".into());
    view! {
        <h1>"Administration"</h1>
        <VaultLock />
        {move || error.get().map(|message| view! { <p class="error" role="alert">{message}</p> })}
        <h2>"Accounts"</h2>
        <form class="card row" on:submit=create>
            <div>
                <label for="new-user">"Username"</label>
                <input id="new-user" required autocomplete="off" prop:value=name on:input=move |ev| set_name.set(event_target_value(&ev)) />
            </div>
            <div>
                <label for="new-password">"Password (12 characters or more)"</label>
                <input id="new-password" type="password" required autocomplete="new-password" prop:value=password
                       on:input=move |ev| set_password.set(event_target_value(&ev)) />
            </div>
            <div style="flex:0;min-width:140px">
                <label for="new-role">"Role"</label>
                <select id="new-role" on:change=move |ev| set_role.set(event_target_value(&ev))>
                    <option value="member" selected>"Member"</option>
                    <option value="guest">"Guest"</option>
                    <option value="admin">"Admin"</option>
                </select>
            </div>
            <button type="submit">"Create account"</button>
        </form>
        <div class="card">
            <table>
                <thead><tr><th>"User"</th><th>"Role"</th><th>"Two-factor"</th><th>"State"</th><th></th></tr></thead>
                <tbody>
                    {move || users.get().into_iter().map(|info| {
                        let id = info.user.id;
                        let owner = info.user.role == "owner";
                        let (label, url) = if info.disabled { ("Enable", "enable") } else { ("Disable", "disable") };
                        view! {
                            <tr>
                                <td>{info.user.username}</td>
                                <td>{info.user.role}</td>
                                <td>{if info.user.totp_enabled { "on" } else { "off" }}</td>
                                <td>{if info.disabled { "disabled" } else { "active" }}</td>
                                <td>{(!owner).then(|| view! {
                                    <button class="secondary" on:click=move |_| act(format!("/api/v1/auth/users/{id}/{url}"))>{label}</button>
                                })}</td>
                            </tr>
                        }
                    }).collect_view()}
                </tbody>
            </table>
        </div>
        <h2>"Your devices"</h2>
        <div class="card">
            {move || if devices.get().is_empty() {
                view! { <p class="muted">"No device enrolled yet: signing in with the cleanroom command line enrols the computer."</p> }.into_any()
            } else {
                view! {
                    <table>
                        <thead><tr><th>"Device"</th><th>"Fingerprint"</th><th>"Last used"</th><th></th></tr></thead>
                        <tbody>
                            {devices.get().into_iter().map(|device| {
                                let id = device.id;
                                view! {
                                    <tr>
                                        <td>{device.name}</td>
                                        <td><code>{device.fingerprint.chars().take(16).collect::<String>()}</code></td>
                                        <td>{device.last_used.unwrap_or_else(|| "never".into())}</td>
                                        <td>{match device.revoked {
                                            Some(at) => view! { <span class="muted">{format!("revoked {at}")}</span> }.into_any(),
                                            None => view! { <button class="secondary" on:click=move |_| revoke(id)>"Revoke"</button> }.into_any(),
                                        }}</td>
                                    </tr>
                                }
                            }).collect_view()}
                        </tbody>
                    </table>
                }.into_any()
            }}
        </div>
        <h2>"Audit log"</h2>
        <div class="card">
            <table>
                <thead><tr><th>"When"</th><th>"Who"</th><th>"What"</th><th>"Detail"</th></tr></thead>
                <tbody>
                    {move || audit.get().into_iter().map(|entry| view! {
                        <tr>
                            <td>{entry.at}</td>
                            <td>{who(entry.user_id)}</td>
                            <td>{entry.action}</td>
                            <td class="muted">{entry.detail.unwrap_or_default()}</td>
                        </tr>
                    }).collect_view()}
                </tbody>
            </table>
        </div>
    }
}

// --------------------------------------------------------------------------- event suggestions

#[component]
fn EventSuggestions(on_accept: impl Fn() + Copy + Send + Sync + 'static) -> impl IntoView {
    let suggestions = RwSignal::new(Vec::<EventSuggestion>::new());
    let error = RwSignal::new(None::<String>);
    spawn_local(async move {
        match get::<Vec<EventSuggestion>>("/api/v1/suggestions/events").await {
            Ok(list) => suggestions.set(list),
            Err(message) => error.set(Some(message)),
        }
    });
    let drop_suggestion = move |id: &str| suggestions.update(|list| list.retain(|s| s.id != id));
    view! {
        <Show when=move || !suggestions.get().is_empty() || error.get().is_some()>
            <h2>"Suggested events"</h2>
            <p class="muted">"Photos taken together, offered as albums. Nothing is created until you accept."</p>
            {move || error.get().map(|message| view! { <p class="error" role="alert">{message}</p> })}
            <div class="grid">
                {move || suggestions.get().into_iter().map(|suggestion| {
                    let (name, set_name) = signal(suggestion.name.clone());
                    let (accept_id, ignore_id) = (suggestion.id.clone(), suggestion.id.clone());
                    let accept = move |_| {
                        let id = accept_id.clone();
                        let body = serde_json::json!({"id": id, "name": name.get_untracked()});
                        spawn_local(async move {
                            match post::<_, Album>("/api/v1/suggestions/events/accept", &body).await {
                                Ok(_) => {
                                    drop_suggestion(&id);
                                    on_accept();
                                }
                                Err(message) => error.set(Some(message)),
                            }
                        });
                    };
                    let ignore = move |_| {
                        let id = ignore_id.clone();
                        spawn_local(async move {
                            let request = Request::post("/api/v1/suggestions/events/ignore");
                            match send_json(request, &serde_json::json!({"id": id})).await {
                                Ok(()) => drop_suggestion(&id),
                                Err(message) => error.set(Some(message)),
                            }
                        });
                    };
                    view! {
                        <figure>
                            <img src=thumbnail_url(&suggestion.cover) alt="" loading="lazy" />
                            <figcaption>
                                <input aria-label="Album name" style="width:100%" prop:value=name on:input=move |ev| set_name.set(event_target_value(&ev)) />
                                <div class="muted">{format!("{} photos{}", suggestion.count, if suggestion.located { " · with places" } else { "" })}</div>
                                <div class="row" style="margin-top:.4rem;flex-wrap:wrap">
                                    <button on:click=accept>"Create album"</button>
                                    <button class="secondary" on:click=ignore>"Ignore"</button>
                                </div>
                            </figcaption>
                        </figure>
                    }
                }).collect_view()}
            </div>
            <h2>"Albums"</h2>
        </Show>
    }
}

// --------------------------------------------------------------------------- people

fn face_url(face: Option<i64>) -> Option<String> {
    face.map(|id| format!("/api/v1/faces/{id}/thumbnail"))
}

#[component]
fn People() -> impl IntoView {
    let viewer = use_viewer();
    let blur = use_blur();
    let people = RwSignal::new(Vec::<Person>::new());
    let open = RwSignal::new(None::<Person>);
    let photos = RwSignal::new(Vec::<MediaItem>::new());
    let error = RwSignal::new(None::<String>);
    let load = move || spawn_local(async move {
        match get::<Vec<Person>>("/api/v1/people").await {
            Ok(list) => people.set(list),
            Err(message) => error.set(Some(message)),
        }
    });
    load();
    let show = move |person: Person| {
        let id = person.id;
        open.set(Some(person));
        photos.set(Vec::new());
        spawn_local(async move {
            match get::<MediaPage>(&format!("/api/v1/people/{id}/photos?limit=500")).await {
                Ok(page) => photos.set(page.items),
                Err(message) => error.set(Some(message)),
            }
        });
    };
    let (name, set_name) = signal(String::new());
    let change = move |body: serde_json::Value| {
        let Some(person) = open.get_untracked() else { return };
        spawn_local(async move {
            let request = Request::patch(&format!("/api/v1/people/{}", person.id));
            match send_json(request, &body).await {
                Ok(()) => {
                    if body.get("hidden").is_some() {
                        open.set(None);
                    } else if let Ok(updated) = get::<Vec<Person>>("/api/v1/people?min=1&hidden=true").await {
                        open.set(updated.into_iter().find(|p| p.id == person.id));
                    }
                    load();
                }
                Err(message) => error.set(Some(message)),
            }
        });
    };
    let merge_into = move |into: i64| {
        let Some(person) = open.get_untracked() else { return };
        spawn_local(async move {
            match post::<_, Person>(&format!("/api/v1/people/{}/merge", person.id), &serde_json::json!({"into": into})).await {
                Ok(merged) => {
                    load();
                    show(merged);
                }
                Err(message) => error.set(Some(message)),
            }
        });
    };
    view! {
        {move || error.get().map(|message| view! { <p class="error" role="alert">{message}</p> })}
        <Show when=move || open.get().is_none() fallback=move || {
            let person = open.get().unwrap();
            let title = person.name.clone().unwrap_or_else(|| "Unnamed person".into());
            let others: Vec<Person> = people.get().into_iter().filter(|p| p.id != person.id).collect();
            view! {
                <p><button class="secondary" on:click=move |_| open.set(None)>"← People"</button></p>
                <h1>{title} " " <span class="muted">{format!("({} photos)", person.photos)}</span></h1>
                <div class="card row">
                    <div>
                        <label for="person-name">"Name"</label>
                        <input id="person-name" placeholder=person.name.clone().unwrap_or_default() prop:value=name
                               on:input=move |ev| set_name.set(event_target_value(&ev)) />
                    </div>
                    <button on:click=move |_| change(serde_json::json!({"name": name.get_untracked()}))>"Rename"</button>
                    <div style="flex:0;min-width:200px">
                        <label for="merge">"Same person as…"</label>
                        <select id="merge" on:change=move |ev| {
                            if let Ok(into) = event_target_value(&ev).parse::<i64>() {
                                merge_into(into);
                            }
                        }>
                            <option value="">"—"</option>
                            {others.into_iter().map(|p| view! {
                                <option value=p.id.to_string()>{p.name.clone().unwrap_or_else(|| format!("Unnamed ({} photos)", p.photos))}</option>
                            }).collect_view()}
                        </select>
                    </div>
                    <button class="secondary" on:click=move |_| change(serde_json::json!({"hidden": true}))>"Hide"</button>
                </div>
                <div class="grid" style="margin-top:1rem">
                    {move || photos.get().into_iter().enumerate().map(|(index, item)| {
                        let (shown, veiled, hint) = (item.path.clone(), item.path.clone(), item.path.clone());
                        view! {
                        <figure>
                            <img src=move || blur.thumbnail(&shown) alt="" loading="lazy" style="cursor:zoom-in"
                                 title=move || blur.hint(&hint)
                                 on:click=move |_| if blur.hidden(&veiled) { blur.reveal(&veiled) } else { viewer.set(Some((photos.get_untracked(), index))) } />
                            <figcaption>{item.date.clone().unwrap_or_else(|| "Unknown date".into())}</figcaption>
                        </figure>
                    }}).collect_view()}
                </div>
            }
        }>
            <h1>"People"</h1>
            <p class="muted">"Faces found in your photos, grouped by person. Name them, merge the same person seen \
                             twice, or hide strangers."</p>
            <Show when=move || people.get().is_empty()>
                <p class="card">"Nobody yet. Faces are looked for from the dashboard (Faces), once an administrator has installed the face models; people seen in fewer than three photos are not listed."</p>
            </Show>
            <div class="grid">
                {move || people.get().into_iter().map(|person| {
                    let chosen = person.clone();
                    let label = person.name.clone().unwrap_or_else(|| "Unnamed".into());
                    view! {
                        <figure style="cursor:pointer" on:click=move |_| { set_name.set(String::new()); show(chosen.clone()); }>
                            {match face_url(person.cover_face) {
                                Some(src) => view! { <img src=src alt="" loading="lazy" /> }.into_any(),
                                None => view! { <div style="aspect-ratio:1;background:var(--line)"></div> }.into_any(),
                            }}
                            <figcaption><strong>{label}</strong>" "<span class="muted">{format!("{} photos", person.photos)}</span></figcaption>
                        </figure>
                    }
                }).collect_view()}
            </div>
        </Show>
    }
}

// --------------------------------------------------------------------------- viewer

/// The photos being viewed and the one shown, shared by every page.
type ViewerState = RwSignal<Option<(Vec<MediaItem>, usize)>>;

fn use_viewer() -> ViewerState {
    expect_context::<ViewerState>()
}

fn megapixels_line(item: &MediaItem) -> Option<String> {
    let (w, h) = (item.width?, item.height?);
    Some(format!("{w} × {h} · {:.1} MP", (w * h) as f64 / 1e6))
}

#[component]
fn Viewer() -> impl IntoView {
    let viewer = use_viewer();
    let blur = use_blur();
    let details = RwSignal::new(None::<MediaDetails>);
    let error = RwSignal::new(None::<String>);
    let current = move || viewer.get().and_then(|(list, index)| list.get(index).cloned());
    let position = move || viewer.get().map(|(list, index)| format!("{} / {}", index + 1, list.len())).unwrap_or_default();
    Effect::new(move |_| {
        if let Some(item) = current() {
            details.set(None);
            let path = item.path.clone();
            spawn_local(async move {
                if let Ok(found) = get::<MediaDetails>(&format!("/api/v1/media/details?path={}", query_encode(&path))).await {
                    details.set(Some(found));
                }
            });
        }
    });
    let step = move |delta: i64| viewer.update(|state| {
        if let Some((list, index)) = state {
            let next = *index as i64 + delta;
            if (0..list.len() as i64).contains(&next) {
                *index = next as usize;
            }
        }
    });
    let close = move || viewer.set(None);
    let mark = move |favorite: Option<bool>, rating: Option<i64>| {
        let Some(item) = viewer.get_untracked().and_then(|(list, index)| list.get(index).cloned()) else { return };
        spawn_local(async move {
            let body = serde_json::json!({"path": item.path, "favorite": favorite, "rating": rating});
            match post::<_, MediaItem>("/api/v1/media/update", &body).await {
                Ok(updated) => viewer.update(|state| {
                    if let Some(slot) = state.as_mut().and_then(|(list, _)| list.iter_mut().find(|m| m.path == updated.path)) {
                        *slot = updated;
                    }
                }),
                Err(message) => error.set(Some(message)),
            }
        });
    };
    let keys = window_event_listener(leptos::ev::keydown, move |event| match event.key().as_str() {
        "ArrowLeft" => step(-1),
        "ArrowRight" => step(1),
        "Escape" => close(),
        "f" | "F" => {
            if let Some(item) = viewer.get_untracked().and_then(|(list, index)| list.get(index).cloned()) {
                mark(Some(!item.favorite), None);
            }
        }
        _ => {}
    });
    let keys = send_wrapper::SendWrapper::new(keys);
    on_cleanup(move || keys.take().remove());
    view! {
        <div class="viewer" role="dialog" aria-modal="true" aria-label="Photo viewer">
            <div class="viewer-stage" on:click=move |_| close()>
                {move || current().map(|item| {
                    let path = query_encode(&item.path);
                    if blur.hidden(&item.path) {
                        view! {
                            <img src=format!("/api/v1/media/preview?path={path}&blur=1") alt="A sensitive photo, blurred"
                                 on:click=|event| event.stop_propagation() />
                        }.into_any()
                    } else if item.kind.as_deref() == Some("video") {
                        view! {
                            <video controls autoplay src=format!("/api/v1/media/original?path={path}")
                                   on:click=|event| event.stop_propagation()></video>
                        }.into_any()
                    } else {
                        view! {
                            <img src=format!("/api/v1/media/preview?path={path}") alt=item.path.rsplit('/').next().unwrap_or_default().to_string()
                                 on:click=|event| event.stop_propagation() />
                        }.into_any()
                    }
                })}
            </div>
            <button class="viewer-nav viewer-prev" aria-label="Previous photo" on:click=move |_| step(-1)>"‹"</button>
            <button class="viewer-nav viewer-next" aria-label="Next photo" on:click=move |_| step(1)>"›"</button>
            <aside class="viewer-info">
                <p class="row" style="justify-content:space-between;align-items:center">
                    <span class="muted">{position}</span>
                    <button class="secondary" aria-label="Close the viewer" on:click=move |_| close()>"✕"</button>
                </p>
                {move || error.get().map(|message| view! { <p class="error" role="alert">{message}</p> })}
                {move || current().map(|item| {
                    let favorite = item.favorite;
                    let rating = item.rating.unwrap_or(0);
                    let name = item.path.rsplit('/').next().unwrap_or_default().to_string();
                    let download = format!("/api/v1/media/original?path={}", query_encode(&item.path));
                    let (veiled, shown) = (item.path.clone(), item.path.clone());
                    view! {
                        <Show when=move || blur.hidden(&shown)>
                            <p><button on:click={let p = veiled.clone(); move |_| blur.reveal(&p)}>"Show this sensitive photo"</button></p>
                        </Show>
                        <h2 style="word-break:break-all">{name.clone()}</h2>
                        <p>{item.date.clone().unwrap_or_else(|| "Unknown date".into())}</p>
                        {item.camera.clone().map(|camera| view! { <p class="muted">{camera}</p> })}
                        {megapixels_line(&item).map(|line| view! { <p class="muted">{line}</p> })}
                        {item.size.map(|size| view! { <p class="muted">{human_size(size)}</p> })}
                        {item.lat.zip(item.lon).map(|(lat, lon)| view! { <p class="muted">{format!("{lat:.5}, {lon:.5}")}</p> })}
                        <p class="row" style="gap:.3rem;flex-wrap:wrap">
                            <button class:secondary=!favorite aria-pressed=favorite.to_string()
                                    on:click=move |_| mark(Some(!favorite), None)>
                                {if favorite { "♥ Favourite" } else { "♡ Favourite" }}</button>
                        </p>
                        <p role="group" aria-label="Rating">
                            {(1..=5).map(|star| view! {
                                <button class="secondary" style="padding:.2rem .45rem" aria-label=format!("{star} stars")
                                        aria-pressed=(star <= rating).to_string()
                                        on:click=move |_| mark(None, Some(if star == rating { 0 } else { star }))>
                                    {if star <= rating { "★" } else { "☆" }}</button>
                            }).collect_view()}
                        </p>
                        <p><a href=download download=name>"Download the original"</a></p>
                    }
                })}
                {move || details.get().filter(|d| !d.faces.is_empty()).map(|d| view! {
                    <h3>"People"</h3>
                    <p>{d.faces.iter().map(|face| face.name.clone().unwrap_or_else(|| "Unnamed".into())).collect::<Vec<_>>().join(", ")}</p>
                })}
                <p class="muted" style="font-size:.85rem">"← → to browse · F favourite · Esc to close"</p>
            </aside>
        </div>
    }
}

// --------------------------------------------------------------------------- blurring

/// Photos to blur (labels that blur) and those revealed in this tab, shared by every page.
#[derive(Clone, Copy)]
struct Blur {
    blurred: RwSignal<std::collections::HashSet<String>>,
    revealed: RwSignal<std::collections::HashSet<String>>,
}

impl Blur {
    fn reload(self) {
        spawn_local(async move {
            if let Ok(paths) = get::<Vec<String>>("/api/v1/sensitive").await {
                self.blurred.set(paths.into_iter().collect());
            }
        });
    }

    fn hidden(self, path: &str) -> bool {
        self.blurred.with(|b| b.contains(path)) && !self.revealed.with(|r| r.contains(path))
    }

    fn reveal(self, path: &str) {
        self.revealed.update(|r| {
            r.insert(path.to_string());
        });
    }

    /// The thumbnail to show: blurred by the server while hidden, so the picture itself is not even downloaded.
    fn thumbnail(self, path: &str) -> String {
        if self.hidden(path) { format!("{}&blur=1", thumbnail_url(path)) } else { thumbnail_url(path) }
    }

    fn hint(self, path: &str) -> String {
        if self.hidden(path) { "Sensitive photo: click to show it".into() } else { String::new() }
    }
}

fn use_blur() -> Blur {
    expect_context::<Blur>()
}

// --------------------------------------------------------------------------- filters and rules

#[component]
fn Filters() -> impl IntoView {
    let blur = use_blur();
    let labels = RwSignal::new(Vec::<LabelCount>::new());
    let albums = RwSignal::new(Vec::<Album>::new());
    let error = RwSignal::new(None::<String>);
    let saved = RwSignal::new(None::<String>);
    let load = move || spawn_local(async move {
        match get::<Vec<LabelCount>>("/api/v1/labels").await {
            Ok(list) => labels.set(list),
            Err(message) => error.set(Some(message)),
        }
        if let Ok(list) = get::<Vec<Album>>("/api/v1/albums?order=name").await {
            albums.set(list.into_iter().filter(|a| a.kind != "smart").collect());
        }
    });
    load();
    let after = move |message: String| {
        saved.set(Some(message));
        error.set(None);
        load();
        blur.reload();
    };
    let (new_name, set_new_name) = signal(String::new());
    let (new_phrases, set_new_phrases) = signal(String::new());
    let (new_blur, set_new_blur) = signal(false);
    let (new_album, set_new_album) = signal(0i64);
    let create = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        let prompts: Vec<String> = new_phrases.get_untracked().lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect();
        let body = serde_json::json!({"name": new_name.get_untracked(), "prompts": prompts, "blur": new_blur.get_untracked(),
                                     "album_id": Some(new_album.get_untracked()).filter(|a| *a > 0)});
        spawn_local(async move {
            match post::<_, LabelCount>("/api/v1/labels", &body).await {
                Ok(label) => {
                    set_new_name.set(String::new());
                    set_new_phrases.set(String::new());
                    after(format!("“{}” created: {} photos.", label.name, label.count));
                }
                Err(message) => error.set(Some(message)),
            }
        });
    };
    let album_options = move |chosen: Option<i64>| {
        let mut options = vec![view! { <option value="0" selected=chosen.is_none()>"No album"</option> }.into_any()];
        for album in albums.get() {
            options.push(view! {
                <option value=album.id.to_string() selected=chosen == Some(album.id)>{album.name.clone()}</option>
            }.into_any());
        }
        options
    };
    view! {
        <h1>"Filters and rules"</h1>
        <p class="muted">"Each filter groups the photos that match its description. A filter can blur its photos everywhere \
                         (click one to show it) and send its photos to an album, including photos imported later; a photo \
                         you take out of that album stays out. Describe a filter in a few short phrases: any language \
                         works, English is the most precise."</p>
        {move || error.get().map(|message| view! { <p class="error" role="alert">{message}</p> })}
        {move || saved.get().map(|message| view! { <p class="card" role="status">{message}</p> })}
        <form class="card" on:submit=create>
            <h2 style="margin-top:0">"New filter"</h2>
            <div class="row">
                <div>
                    <label for="filter-name">"Name"</label>
                    <input id="filter-name" required prop:value=new_name on:input=move |ev| set_new_name.set(event_target_value(&ev)) />
                </div>
                <div style="flex:0;min-width:200px">
                    <label for="filter-album">"Send to album"</label>
                    <select id="filter-album" on:change=move |ev| set_new_album.set(event_target_value(&ev).parse().unwrap_or(0))>
                        {move || album_options(None)}
                    </select>
                </div>
            </div>
            <label for="filter-phrases">"What it shows (one phrase per line)"</label>
            <textarea id="filter-phrases" rows="3" placeholder="a birthday cake with candles"
                      prop:value=new_phrases on:input=move |ev| set_new_phrases.set(event_target_value(&ev))></textarea>
            <p class="row">
                <label class="check"><input type="checkbox" prop:checked=new_blur on:change=move |ev| set_new_blur.set(event_target_checked(&ev)) />
                    " Blur these photos"</label>
                <button type="submit">"Create the filter"</button>
            </p>
        </form>
        {move || labels.get().into_iter().map(|label| {
            let id = label.id.clone();
            let detector = label.kind == "sensitive";
            let (name, set_name) = signal(label.name.clone());
            let (phrases, set_phrases) = signal(label.prompts.join("\n"));
            let (blurs, set_blurs) = signal(label.blur);
            let (album, set_album) = signal(label.album_id.unwrap_or(0));
            let save_id = id.clone();
            let save = move |_| {
                let mut body = serde_json::json!({"name": name.get_untracked(), "blur": blurs.get_untracked(),
                                                  "album_id": album.get_untracked()});
                if !detector {
                    let prompts: Vec<String> = phrases.get_untracked().lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect();
                    body["prompts"] = serde_json::json!(prompts);
                }
                let id = save_id.clone();
                spawn_local(async move {
                    match send_json(Request::patch(&format!("/api/v1/labels/{id}")), &body).await {
                        Ok(()) => after("Saved: the rules are being applied.".into()),
                        Err(message) => error.set(Some(message)),
                    }
                });
            };
            let remove = move |_| {
                let id = id.clone();
                spawn_local(async move {
                    match delete(&format!("/api/v1/labels/{id}")).await {
                        Ok(()) => after("Filter removed.".into()),
                        Err(message) => error.set(Some(message)),
                    }
                });
            };
            let chosen = label.album_id;
            view! {
                <div class="card" style="margin-top:.8rem">
                    <div class="row">
                        <div>
                            <label>"Name"</label>
                            <input prop:value=name on:input=move |ev| set_name.set(event_target_value(&ev)) />
                        </div>
                        <div style="flex:0;min-width:200px">
                            <label>"Send to album"</label>
                            <select on:change=move |ev| set_album.set(event_target_value(&ev).parse().unwrap_or(0))>
                                {move || album_options(chosen)}
                            </select>
                        </div>
                        <span class="muted" style="flex:0;white-space:nowrap">{format!("{} photos", label.count)}</span>
                    </div>
                    {if detector {
                        view! { <p class="muted">"Found by the sensitive picture detector (see the dashboard)."</p> }.into_any()
                    } else {
                        view! {
                            <textarea rows="3" prop:value=phrases on:input=move |ev| set_phrases.set(event_target_value(&ev))></textarea>
                        }.into_any()
                    }}
                    <p class="row">
                        <label class="check"><input type="checkbox" prop:checked=blurs on:change=move |ev| set_blurs.set(event_target_checked(&ev)) />
                            " Blur these photos"</label>
                        <button on:click=save>"Save"</button>
                        <button class="secondary" on:click=remove>"Remove"</button>
                    </p>
                </div>
            }
        }).collect_view()}
    }
}

// --------------------------------------------------------------------------- album passwords

/// Protects an album with a password, changes or removes it, or locks the album again.
#[component]
fn AlbumLock(id: i64, locked: bool, back: impl Fn() + Clone + Send + Sync + 'static) -> impl IntoView {
    let (password, set_password) = signal(String::new());
    let message = RwSignal::new(None::<(String, bool)>);
    let protect = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        let body = serde_json::json!({"password": password.get_untracked()});
        spawn_local(async move {
            match send_json(Request::post(&format!("/api/v1/albums/{id}/password")), &body).await {
                Ok(()) => {
                    set_password.set(String::new());
                    message.set(Some(("Password saved: the album's photos are hidden everywhere else while it is locked.".into(), false)));
                }
                Err(error) => message.set(Some((error, true))),
            }
        });
    };
    let unprotect = move |_| spawn_local(async move {
        match send_json(Request::post(&format!("/api/v1/albums/{id}/password")), &serde_json::json!({"password": null})).await {
            Ok(()) => message.set(Some(("Password removed.".into(), false))),
            Err(error) => message.set(Some((error, true))),
        }
    });
    let lock_now = {
        let back = back.clone();
        move |_| {
            let back = back.clone();
            spawn_local(async move {
                if post_empty(&format!("/api/v1/albums/{id}/lock")).await.is_ok() {
                    back();
                }
            });
        }
    };
    view! {
        <form class="card row" on:submit=protect>
            <div>
                <label for="album-password">{if locked { "Locked with a password: change it" } else { "Protect with a password" }}</label>
                <input id="album-password" type="password" autocomplete="new-password" minlength="4" prop:value=password
                       on:input=move |ev| set_password.set(event_target_value(&ev)) />
            </div>
            <button type="submit">{if locked { "Change" } else { "Lock with this password" }}</button>
            {locked.then(|| view! {
                <button type="button" class="secondary" on:click=lock_now.clone()>"Lock now"</button>
                <button type="button" class="secondary" on:click=unprotect>"Remove the password"</button>
            })}
        </form>
        {move || message.get().map(|(text, failed)| if failed {
            view! { <p class="error" role="alert">{text}</p> }.into_any()
        } else {
            view! { <p class="card" role="status">{text}</p> }.into_any()
        })}
    }
}

// --------------------------------------------------------------------------- encrypted vault

#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
struct VaultStatus {
    vault: bool,
    locked: bool,
    passphrase: bool,
}

/// The library is in a locked vault: give the 24 words (or the passphrase) to mount it.
#[component]
fn VaultUnlock(status: VaultStatus) -> impl IntoView {
    let use_words = RwSignal::new(!status.passphrase);
    let (secret, set_secret) = signal(String::new());
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let submit = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        busy.set(true);
        error.set(None);
        let body = if use_words.get_untracked() {
            serde_json::json!({"words": secret.get_untracked()})
        } else {
            serde_json::json!({"passphrase": secret.get_untracked()})
        };
        spawn_local(async move {
            match post::<_, serde_json::Value>("/api/v1/vault/unlock", &body).await {
                Ok(_) => {
                    set_secret.set(String::new());
                    let _ = web_sys::window().map(|w| w.location().reload());
                }
                Err(message) => {
                    error.set(Some(message));
                    busy.set(false);
                }
            }
        });
    };
    view! {
        <main>
            <form class="card login" on:submit=submit>
                <h1>"🔒 Locked library"</h1>
                <p class="muted">"This library is encrypted. Its photos are only decrypted in memory, once unlocked."</p>
                {move || if use_words.get() {
                    view! {
                        <label for="vault-secret">"The 24 words of the master key"</label>
                        <textarea id="vault-secret" rows="4" required autocomplete="off" spellcheck="false"
                                  prop:value=secret on:input=move |ev| set_secret.set(event_target_value(&ev))></textarea>
                    }.into_any()
                } else {
                    view! {
                        <label for="vault-secret">"Passphrase"</label>
                        <input id="vault-secret" type="password" required autocomplete="current-password"
                               prop:value=secret on:input=move |ev| set_secret.set(event_target_value(&ev)) />
                    }.into_any()
                }}
                {move || error.get().map(|message| view! { <p class="error" role="alert">{message}</p> })}
                <p>
                    <button type="submit" disabled=move || busy.get()>
                        {move || if busy.get() { "Unlocking…" } else { "Unlock" }}
                    </button>
                    {status.passphrase.then(|| view! {
                        " "
                        <button type="button" class="secondary" on:click=move |_| {
                            use_words.update(|w| *w = !*w);
                            set_secret.set(String::new());
                        }>
                            {move || if use_words.get() { "Use the passphrase" } else { "Use the 24 words" }}
                        </button>
                    })}
                </p>
            </form>
        </main>
    }
}

/// On the Administration page of a library kept in a vault: lock it now.
#[component]
fn VaultLock() -> impl IntoView {
    let status = RwSignal::new(None::<VaultStatus>);
    spawn_local(async move {
        if let Ok(found) = get::<VaultStatus>("/api/v1/vault/status").await {
            status.set(Some(found));
        }
    });
    let lock = move |_| spawn_local(async move {
        if post_empty("/api/v1/vault/lock").await.is_ok() {
            // The server unmounts the library and comes back sealed: the reload then shows the unlock page.
            for _ in 0..50 {
                if get::<VaultStatus>("/api/v1/vault/status").await.is_ok_and(|s| s.locked) {
                    break;
                }
            }
            let _ = web_sys::window().map(|w| w.location().reload());
        }
    });
    view! {
        {move || status.get().filter(|s| s.vault).map(|_| view! {
            <section class="card row">
                <div>
                    <h2>"Encrypted vault"</h2>
                    <p class="muted">"The library is decrypted in memory only. Locking unmounts it: nobody can use it until the 24 words or the passphrase are given again."</p>
                </div>
                <button on:click=lock>"Lock now"</button>
            </section>
        })}
    }
}

// --------------------------------------------------------------------------- map

// A thin bridge to Leaflet (crates/web/vendor/leaflet), loaded by index.html. Markers are built with DOM calls,
// never from HTML strings, so no path can inject markup.
#[wasm_bindgen::prelude::wasm_bindgen(inline_js = r#"
let map = null, layer = null, pick = null;
export function map_open(element, on_move, on_pick) {
    map_close();
    map = L.map(element, { worldCopyJump: true, minZoom: 2 }).setView([30, 0], 2);
    // Tiles come through the server, which keeps them (crates/server/src/tiles.rs): the tile server never sees
    // this browser.
    L.tileLayer('/api/v1/tiles/{z}/{x}/{y}', {
        maxZoom: 19,
        attribution: '&copy; <a href="https://www.openstreetmap.org/copyright" target="_blank" rel="noopener">OpenStreetMap</a> contributors',
    }).addTo(map);
    layer = L.layerGroup().addTo(map);
    pick = on_pick;
    map.on('moveend', () => on_move(map.getZoom()));
}
export function map_show(places, fit) {
    if (!map) return;
    layer.clearLayers();
    places.forEach((p, i) => {
        const size = Math.round(Math.min(76, 40 + Math.log2(p.count) * 6));
        const box = document.createElement('div');
        box.className = 'place';
        const img = document.createElement('img');
        img.src = p.thumb;
        img.alt = '';
        const badge = document.createElement('span');
        badge.textContent = p.count;
        box.append(img, badge);
        const icon = L.divIcon({ html: box, className: 'place-icon', iconSize: [size, size] });
        L.marker([p.lat, p.lon], { icon, title: p.title, keyboard: true }).on('click', () => {
            pick(i);
            setTimeout(() => document.getElementById('place-photos')?.scrollIntoView({ behavior: 'smooth' }), 50);
        }).addTo(layer);
    });
    if (fit && places.length) {
        map.fitBounds(places.map(p => [p.lat, p.lon]), { padding: [40, 40], maxZoom: 12 });
    }
}
export function map_close() {
    if (map) {
        map.remove();
        map = null;
        layer = null;
        pick = null;
    }
}
"#)]
extern "C" {
    fn map_open(element: &wasm_bindgen::JsValue, on_move: &Closure<dyn Fn(u32)>, on_pick: &Closure<dyn Fn(u32)>);
    fn map_show(places: &wasm_bindgen::JsValue, fit: bool);
    fn map_close();
}

fn date_span(first: &Option<String>, last: &Option<String>) -> String {
    let day = |d: &String| d.get(..10).unwrap_or(d).to_string();
    match (first, last) {
        (Some(f), Some(l)) if day(f) == day(l) => day(f),
        (Some(f), Some(l)) => format!("{} → {}", day(f), day(l)),
        _ => String::new(),
    }
}

/// The world map: one point per group of photos taken nearby; a point opens its photos.
#[component]
fn MapPage() -> impl IntoView {
    let viewer = use_viewer();
    let blur = use_blur();
    let places = RwSignal::new(Vec::<Place>::new());
    let picked = RwSignal::new(None::<Place>);
    let photos = RwSignal::new(Vec::<MediaItem>::new());
    let error = RwSignal::new(None::<String>);
    let fitted = StoredValue::new(false);
    let node = NodeRef::<leptos::html::Div>::new();

    let load = move |zoom: u32| spawn_local(async move {
        match get::<Vec<Place>>(&format!("/api/v1/places?zoom={zoom}")).await {
            Ok(found) => {
                let fit = !fitted.get_value();
                fitted.set_value(true);
                let markers: Vec<serde_json::Value> = found.iter().map(|p| serde_json::json!({
                    "lat": p.lat, "lon": p.lon, "count": p.count, "thumb": blur.thumbnail(&p.cover),
                    "title": format!("{} photos {}", p.count, date_span(&p.first, &p.last)),
                })).collect();
                places.set(found);
                if let Ok(value) = js_sys::JSON::parse(&serde_json::Value::Array(markers).to_string()) {
                    map_show(&value, fit);
                }
            }
            Err(message) => error.set(Some(message)),
        }
    });
    let pick = move |index: usize| {
        let Some(place) = places.with_untracked(|p| p.get(index).cloned()) else { return };
        picked.set(Some(place.clone()));
        photos.set(Vec::new());
        spawn_local(async move {
            let url = format!("/api/v1/places/photos?south={}&west={}&north={}&east={}&limit=500",
                              place.south, place.west, place.north, place.east);
            match get::<MediaPage>(&url).await {
                Ok(page) => photos.set(page.items),
                Err(message) => error.set(Some(message)),
            }
        });
    };

    let callbacks = StoredValue::new_local(None::<(Closure<dyn Fn(u32)>, Closure<dyn Fn(u32)>)>);
    Effect::new(move |_| {
        let Some(element) = node.get() else { return };
        if callbacks.with_value(Option::is_some) {
            return;
        }
        let on_move = Closure::<dyn Fn(u32)>::new(move |zoom: u32| load(zoom));
        let on_pick = Closure::<dyn Fn(u32)>::new(move |index: u32| pick(index as usize));
        map_open(&element.into(), &on_move, &on_pick);
        callbacks.set_value(Some((on_move, on_pick)));
        load(2);
    });
    on_cleanup(map_close);

    view! {
        <h1>"Map"</h1>
        <p class="muted">"Where your photos were taken, from their GPS tags. Click a point to see its photos. \
                         The map itself comes from OpenStreetMap, which sees the areas you look at, never your photos."</p>
        {move || error.get().map(|message| view! { <p class="error" role="alert">{message}</p> })}
        <div id="map" node_ref=node></div>
        <p class="muted">{move || {
            let (groups, total) = places.with(|p| (p.len(), p.iter().map(|x| x.count).sum::<i64>()));
            format!("{total} photos with a location, in {groups} places at this zoom.")
        }}</p>
        {move || picked.get().map(|place| {
            let when = date_span(&place.first, &place.last);
            view! {
                <section class="card" id="place-photos">
                    <h2>{format!("{} photos here", place.count)} " " <span class="muted">{when}</span></h2>
                    <div class="grid">
                        {move || photos.get().into_iter().enumerate().map(|(index, item)| {
                            let (shown, veiled, hint) = (item.path.clone(), item.path.clone(), item.path.clone());
                            view! {
                                <figure>
                                    <img src=move || blur.thumbnail(&shown) alt="" loading="lazy" style="cursor:zoom-in"
                                         title=move || blur.hint(&hint)
                                         on:click=move |_| if blur.hidden(&veiled) { blur.reveal(&veiled) } else {
                                             viewer.set(Some((photos.get_untracked(), index)))
                                         } />
                                </figure>
                            }
                        }).collect_view()}
                    </div>
                </section>
            }
        })}
    }
}
