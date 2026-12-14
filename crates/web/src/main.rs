//! Cleanroom web dashboard: sign-in, live library and job status, and the gallery.
//!
//! The session lives in an HttpOnly cookie set by the server: this code never sees a token. Every request carries
//! the `X-Cleanroom-Web` header, which the server requires for changes made with the cookie (cross-site requests
//! cannot add it).

use std::collections::HashMap;

use cleanroom_api::{
    Album, ApiError, Event, Job, JobKind, JobRequest, JobState, LibraryStats, MediaItem, MediaPage, Me, Progress, Share,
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

async fn post_empty(url: &str) -> Result<(), String> {
    let response = Request::post(url).header(WEB_HEADER, "1").send().await.map_err(|e| e.to_string())?;
    if response.ok() { Ok(()) } else { Err(failure(response).await) }
}

fn gigabytes(bytes: i64) -> String {
    format!("{:.1} GB", bytes as f64 / 1e9)
}

// --------------------------------------------------------------------------- app

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Dashboard,
    Gallery,
    Albums,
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
    spawn_local(async move {
        if let Ok(user) = get::<Me>("/api/v1/auth/me").await {
            me.set(Some(user));
        }
        checked.set(true);
    });
    view! {
        <Show when=move || checked.get() fallback=|| view! { <p class="muted" style="padding:2rem">"Loading…"</p> }>
            <Show when=move || me.get().is_some() fallback=move || view! { <Login me=me /> }>
                <Shell me=me />
            </Show>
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
            <nav>{tab(Page::Dashboard, "Dashboard")}{tab(Page::Gallery, "Gallery")}{tab(Page::Albums, "Albums")}</nav>
            <span class="muted">{move || me.get().map(|m| m.user.username).unwrap_or_default()}</span>
            <button class="secondary" on:click=sign_out>"Sign out"</button>
        </header>
        <main>
            {move || match page.get() {
                Page::Dashboard => view! { <Dashboard /> }.into_any(),
                Page::Gallery => view! { <Gallery /> }.into_any(),
                Page::Albums => view! { <Albums /> }.into_any(),
            }}
        </main>
    }
}

// --------------------------------------------------------------------------- dashboard

#[component]
fn Dashboard() -> impl IntoView {
    let stats = RwSignal::new(None::<LibraryStats>);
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
                <div class="card stat"><strong>{gigabytes(s.bytes)}</strong><span>"on disk"</span></div>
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
        </div>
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
    let items = RwSignal::new(Vec::<MediaItem>::new());
    let total = RwSignal::new(0i64);
    let error = RwSignal::new(None::<String>);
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
        {move || error.get().map(|message| view! { <p class="error" role="alert">{message}</p> })}
        <div class="grid">
            {move || items.get().into_iter().map(|item| {
                let src = format!("/api/v1/thumbnail?path={}", query_encode(&item.path));
                let name = item.path.rsplit('/').next().unwrap_or_default().to_string();
                let caption = item.date.clone().unwrap_or_else(|| "Unknown date".into());
                view! {
                    <figure>
                        <img src=src alt=name.clone() loading="lazy" />
                        <figcaption title=name>{caption}</figcaption>
                    </figure>
                }
            }).collect_view()}
        </div>
        <Show when=move || (items.get().len() as i64) < total.get()>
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
    view! {
        <Show when=move || open.get().is_none() fallback=move || view! {
            <AlbumView album=open.get().unwrap() back=move || { open.set(None); load(); } />
        }>
            <h1>"Albums"</h1>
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
            <div class="grid" style="margin-top:1rem">
                {move || albums.get().into_iter().map(|album| {
                    let cover = album.cover.clone().map(|c| format!("/api/v1/thumbnail?path={}", query_encode(&c)));
                    let label = format!("{} · {}", album.count, if album.kind == "smart" { "smart" } else { "items" });
                    let chosen = album.clone();
                    view! {
                        <figure style="cursor:pointer" on:click=move |_| open.set(Some(chosen.clone()))>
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
        <p><button class="secondary" on:click=move |_| back()>"← Albums"</button></p>
        <h1>{album.name.clone()} " " <span class="muted">{format!("({})", album.count)}</span></h1>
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
            {move || items.get().into_iter().map(|item| view! {
                <figure>
                    <img src=format!("/api/v1/thumbnail?path={}", query_encode(&item.path)) alt="" loading="lazy" />
                    <figcaption>{item.date.clone().unwrap_or_else(|| "Unknown date".into())}</figcaption>
                </figure>
            }).collect_view()}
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
