//! The mirror pages through the router (M5-4, issue #25): every policy
//! change and repair is previewed and then confirmed as a signed-in browser
//! does it, by reading the forms off the pages. The worker is stepped by
//! hand.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cloude_pool::auth::{Auth, AuthPolicy, Password};
use cloude_pool::clock::{Clock, FakeClock, WallClock};
use cloude_pool::hosts::{Condition, HostId, Lifecycle, Registry};
use cloude_pool::http::dav::{Dav, DavOptions};
use cloude_pool::http::{AccountAdmin, LoginLimiter, LoginLimits, SESSION_COOKIE, router};
use cloude_pool::mirrors::{Below, JobState, MirrorChange, RETRY_AFTER_MS, TOTAL_ENTRIES};
use cloude_pool::namespace::MirrorChoice::{self, Exclude, Include};
use cloude_pool::plugins::PluginSet;
use common::mirror::{MIB, World};
use common::{metadata_path, p, raw_pool};
use tower::ServiceExt;

const NOW: i64 = 1_800_000_000_000;
const HOST: &str = "pool.test:8443";
const ORIGIN: &str = "https://pool.test:8443";

struct Site {
    w: World,
    router: Router,
    cookie: String,
    csrf: String,
}

struct Reply {
    status: StatusCode,
    location: String,
    text: String,
}

impl Site {
    /// Hosts of 5 accounts, except those named with another number; the
    /// first `targets` of them are root targets.
    async fn new(hosts: &[(&str, usize)], targets: usize) -> (Self, Vec<HostId>) {
        Self::build(hosts, targets, false).await
    }

    /// With `observed`, the accounts' health is watched on the fake clock.
    async fn build(hosts: &[(&str, usize)], targets: usize, observed: bool) -> (Self, Vec<HostId>) {
        let clock = Arc::new(FakeClock::new(NOW as u64));
        let mut w = World::new().await;
        w.clock = observed.then(|| Arc::clone(&clock));
        let mut ids = Vec::new();
        for (i, (label, accounts)) in hosts.iter().enumerate() {
            let host = w.host(label, *accounts).await;
            if i < targets {
                w.choose("/", host, Some(Include)).await;
            }
            ids.push(host);
        }
        w.open().await;
        let store = &w.t().store;
        let wall = Arc::clone(&clock) as Arc<dyn WallClock>;
        let auth = Auth::new(store, Arc::clone(&wall), AuthPolicy::default()).unwrap();
        let password = Password::new("correct horse battery staple").unwrap();
        auth.create_owner("owner", &password).await.unwrap();
        let dav = Dav::new(
            store,
            Arc::clone(w.pool.as_ref().unwrap()),
            Arc::clone(&wall),
            DavOptions::default(),
        );
        let mirrors = Arc::clone(w.mirrors.as_ref().unwrap());
        let router = router(
            auth.clone(),
            wall,
            LoginLimiter::new(LoginLimits::default(), clock as Arc<dyn Clock>),
            AccountAdmin::new(store, PluginSet::builtin()),
            Some((dav, mirrors)),
            None,
        );
        let session = auth.login("owner", &password).await.unwrap();
        let site = Self {
            w,
            router,
            cookie: format!("{SESSION_COOKIE}={}", *session.token.to_text()),
            csrf: session.token.csrf_token(),
        };
        (site, ids)
    }

    async fn sign_in(&mut self) {
        let clock = Arc::new(FakeClock::new(NOW as u64));
        let auth = Auth::new(&self.w.t().store, clock, AuthPolicy::default()).unwrap();
        let password = Password::new("correct horse battery staple").unwrap();
        let session = auth.login("owner", &password).await.unwrap();
        self.cookie = format!("{SESSION_COOKIE}={}", *session.token.to_text());
        self.csrf = session.token.csrf_token();
    }

    async fn send(&self, request: Request<Body>) -> Reply {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let location = response
            .headers()
            .get(header::LOCATION)
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        Reply {
            status,
            location,
            text: String::from_utf8(body.to_vec()).unwrap(),
        }
    }

    async fn get(&self, path: &str) -> Reply {
        self.send(
            Request::get(path)
                .header(header::HOST, HOST)
                .header(header::COOKIE, &self.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    async fn page(&self, path: &str) -> String {
        let reply = self.get(path).await;
        assert_eq!(reply.status, StatusCode::OK, "{path}: {}", reply.text);
        reply.text
    }

    async fn post(&self, path: &str, body: String) -> Reply {
        self.send(
            Request::post(path)
                .header(header::HOST, HOST)
                .header(header::COOKIE, &self.cookie)
                .header(header::ORIGIN, ORIGIN)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
    }

    async fn act(&self, path: &str) -> Reply {
        self.post(path, format!("csrf={}", self.csrf)).await
    }

    async fn preview(&self, path: &str, host: HostId, choice: &str, below: bool) -> String {
        let query = serde_urlencoded::to_string([
            ("path", path),
            ("host", &host.get().to_string()),
            ("choice", choice),
            ("below", if below { "1" } else { "" }),
        ])
        .unwrap();
        self.page(&format!("/admin/mirrors/preview?{query}")).await
    }

    /// Previews and confirms.
    async fn change(&self, path: &str, host: HostId, choice: &str, below: bool) -> Reply {
        let page = self.preview(path, host, choice, below).await;
        self.post(
            "/admin/mirrors/confirm",
            form(&page, "/admin/mirrors/confirm"),
        )
        .await
    }

    async fn step(&self) {
        self.w.mirrors().step(NOW).await.unwrap();
    }
}

/// The hidden fields of the form on `page` that posts to `action`, as a
/// request body.
fn form(page: &str, action: &str) -> String {
    let start = page
        .find(&format!(r#"<form method="post" action="{action}""#))
        .unwrap_or_else(|| panic!("no form {action}: {page}"));
    let form = &page[start..start + page[start..].find("</form>").unwrap()];
    let fields: Vec<(String, String)> = form
        .split("<input type=\"hidden\" name=\"")
        .skip(1)
        .map(|input| {
            let (name, rest) = input.split_once('"').unwrap();
            let value = rest.strip_prefix(" value=\"").unwrap();
            let value = value.split_once('"').unwrap().0;
            assert!(!value.contains('&'), "an escaped value: {value}");
            (name.to_owned(), value.to_owned())
        })
        .collect();
    serde_urlencoded::to_string(fields).unwrap()
}

#[tokio::test]
async fn a_folder_is_mirrored_to_another_host_after_its_preview() {
    let (site, ids) = Site::new(&[("A", 5), ("B", 5)], 1).await;
    let b = ids[1];
    site.w.t().ns.create_dir(&p("/d")).await.unwrap();
    let old = site.w.put("/d/f", &[1; 100]).await;
    let new = site.w.put("/d/f", &[2; 200]).await;
    site.w.put("/g", &[3; 100]).await;

    let page = site.preview("/d", b, "include", false).await;
    for expected in [
        "Nothing has changed yet.",
        "no now, yes afterwards",
        "<dt>Targets afterwards</dt><dd>A, B</dd>",
        "1 files (2 versions, older ones included): 6 objects",
        "5 accounts can take data now",
    ] {
        assert!(page.contains(expected), "{expected}: {page}");
    }
    let generation = site.w.t().ns.mirror_generation().await.unwrap();
    assert!(site.w.mirrors().step(NOW).await.unwrap().is_empty());

    // Not without the CSRF token, nor without a preview's token.
    let body = form(&page, "/admin/mirrors/confirm");
    let no_csrf = body.replace(&site.csrf, "x");
    let reply = site.post("/admin/mirrors/confirm", no_csrf).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let (no_token, _) = body.split_once("&token=").unwrap();
    let reply = site
        .post("/admin/mirrors/confirm", no_token.to_owned())
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text);
    assert_eq!(site.w.t().ns.mirror_generation().await.unwrap(), generation);

    let reply = site.post("/admin/mirrors/confirm", body).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.text);
    assert_eq!(reply.location, "/admin/files/d");
    let waiting = site.page("/admin/files/d").await;
    assert!(
        waiting.contains("<td>B</td><td>yes</td><td>include</td>"),
        "{waiting}"
    );
    assert!(waiting.contains("0 of 1 files complete (0 of 200 bytes); 1 without a copy"));
    let file = site.page("/admin/files/d/f").await;
    assert!(
        file.contains(r#"<td>B</td><td>yes</td><td class="warn">no copy yet</td>"#),
        "{file}"
    );

    site.step().await;
    assert!(site.w.complete_on(old, b).await && site.w.complete_on(new, b).await);
    let done = site.page("/admin/files/d").await;
    assert!(
        done.contains("1 of 1 files complete (200 of 200 bytes)</td>"),
        "{done}"
    );
    assert!(done.contains("<td>2 of 2 target hosts complete</td>"));
    // Outside the folder nothing changed.
    let file = site.page("/admin/files/g").await;
    assert!(
        file.contains("<td>B</td><td>no</td><td>not a target</td>"),
        "{file}"
    );
}

#[tokio::test]
async fn a_host_is_removed_from_a_file_and_its_page_says_how_far_that_is() {
    let (site, ids) = Site::new(&[("A", 5), ("B", 5), ("C", 5)], 3).await;
    let (a, b) = (ids[0], ids[1]);
    let version = site.w.put("/f", &[1; 100]).await;

    let page = site.preview("/f", a, "exclude", false).await;
    assert!(
        page.contains("1 files' copies on A") || page.contains("1 files&#39;"),
        "{page}"
    );
    assert!(page.contains("2 other complete mirrors of every version"));
    site.w.set_down(a, true);
    let reply = site
        .post(
            "/admin/mirrors/confirm",
            form(&page, "/admin/mirrors/confirm"),
        )
        .await;
    assert_eq!(reply.location, "/admin/files/f", "{}", reply.text);
    site.step().await;
    let file = site.page("/admin/files/f").await;
    for expected in [
        r#"<td>A</td><td>no</td><td class="warn">excluded; cleanup pending</td>"#,
        "1 open jobs, 1 of them blocked (all versions)",
        "remove of version",
    ] {
        assert!(file.contains(expected), "{expected}: {file}");
    }

    site.w.set_down(a, false);
    site.w.mirrors().step(NOW + RETRY_AFTER_MS).await.unwrap();
    assert_eq!(site.w.objects_on(a), 0);
    let file = site.page("/admin/files/f").await;
    assert!(file.contains("<td>A</td><td>no</td><td>not a target</td>"));
    assert!(file.contains("<dt>Mirror backlog</dt><dd>none</dd>"));

    // Now only two mirrors are left: the page explains and offers nothing,
    // and a confirmation made up from another form is refused as well.
    let page = site.preview("/f", b, "exclude", false).await;
    assert!(
        page.contains("Not possible: 1 versions would keep fewer than 2 other complete mirrors"),
        "{page}"
    );
    assert!(page.contains(&format!(
        "<td>/f</td><td class=\"num\">{}</td><td class=\"num\">1</td>",
        version.get()
    )));
    assert!(!page.contains("/admin/mirrors/confirm"));
    let change = MirrorChange {
        choice: Some(Exclude),
        replace_below: false,
    };
    let seen = site.w.mirrors().preview(&p("/f"), b, change).await.unwrap();
    let forged = format!(
        "csrf={}&path=/f&host={}&choice=exclude&token={}",
        site.csrf,
        b.get(),
        seen.token.to_hex()
    );
    let reply = site.post("/admin/mirrors/confirm", forged).await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.text);
    assert!(site.w.complete_on(version, b).await);
}

#[tokio::test]
async fn a_stale_preview_is_refused_and_changes_nothing() {
    let (site, ids) = Site::new(&[("A", 5), ("B", 5), ("C", 5)], 3).await;
    site.w.t().ns.create_dir(&p("/d")).await.unwrap();
    site.w.put("/d/f", &[1; 100]).await;
    let page = site.preview("/d", ids[0], "exclude", false).await;
    // A file was added: its copy was not in the preview.
    site.w.put("/d/later", &[1; 100]).await;
    let body = form(&page, "/admin/mirrors/confirm");
    let reply = site.post("/admin/mirrors/confirm", body.clone()).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(reply.text.contains("Preview it again"), "{}", reply.text);
    // The token is for exactly what was shown.
    let page = site.preview("/d", ids[0], "exclude", false).await;
    let body = form(&page, "/admin/mirrors/confirm");
    for (from, to) in [
        ("below=&", "below=1&"),
        ("choice=exclude", "choice=inherit"),
    ] {
        assert!(body.contains(from), "{body}");
        let reply = site
            .post("/admin/mirrors/confirm", body.replace(from, to))
            .await;
        assert_eq!(reply.status, StatusCode::CONFLICT, "{to}");
    }
    assert!(site.w.mirrors().jobs(10).await.unwrap().is_empty());
    assert_eq!(
        site.w.t().ns.mirror_targets(&p("/d")).await.unwrap().len(),
        3
    );
}

#[tokio::test]
async fn own_choices_below_stay_unless_their_replacement_is_confirmed() {
    let (site, ids) = Site::new(&[("A", 5), ("B", 5), ("C", 5)], 3).await;
    let a = ids[0];
    let ns = &site.w.t().ns;
    for dir in ["/d", "/d/keep", "/d/plain"] {
        ns.create_dir(&p(dir)).await.unwrap();
    }
    site.w.choose("/d/keep", a, Some(Include)).await;
    // Another host's choice is never part of it.
    site.w.choose("/d/keep", ids[1], Some(Include)).await;
    let kept = site.w.put("/d/keep/f", &[1; 100]).await;
    let plain = site.w.put("/d/plain/f", &[1; 100]).await;

    let page = site.preview("/d", a, "exclude", false).await;
    assert!(
        page.contains("1 entries below choose the opposite"),
        "{page}"
    );
    let folder = site.page("/admin/files/d").await;
    assert!(folder.contains("<td>1 include, 0 exclude</td>"), "{folder}");
    let reply = site.change("/d", a, "exclude", false).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.text);
    site.step().await;
    assert!(site.w.complete_on(kept, a).await);
    assert!(!site.w.complete_on(plain, a).await);

    // A choice that agrees goes as well: it would not follow later changes.
    site.w.choose("/d/plain", a, Some(Exclude)).await;
    let page = site.preview("/d", a, "exclude", true).await;
    assert!(
        page.contains("2 are removed; everything below follows"),
        "{page}"
    );
    assert!(
        page.contains("1 files"),
        "only the kept one is left: {page}"
    );
    let reply = site.change("/d", a, "exclude", true).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.text);
    site.step().await;
    assert_eq!(site.w.objects_on(a), 0);
    let choices = ns.mirror_choices(&p("/d/keep")).await.unwrap();
    assert_eq!(choices.into_iter().collect::<Vec<_>>(), [(ids[1], Include)]);

    // Included again with everything below, whatever it says.
    site.w.choose("/d/plain", a, Some(Exclude)).await;
    let reply = site.change("/d", a, "include", true).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.text);
    site.step().await;
    assert!(site.w.complete_on(kept, a).await && site.w.complete_on(plain, a).await);
    // Inherit drops the own choice; nothing has to be copied for it.
    let reply = site.change("/d", a, "inherit", false).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.text);
    assert!(ns.mirror_choices(&p("/d")).await.unwrap().is_empty());
    assert!(site.w.mirrors().step(NOW).await.unwrap().is_empty());
}

#[tokio::test]
async fn blocked_jobs_are_foretold_listed_cancelled_and_retried() {
    let (site, ids) = Site::new(&[("A", 5), ("small", 2)], 1).await;
    let small = ids[1];
    site.w.put("/f", &vec![1; MIB as usize]).await;
    let page = site.preview("/", small, "include", false).await;
    assert!(
        page.contains(
            "2 accounts of the host can take data now, and the largest of these files needs 5"
        ),
        "{page}"
    );
    let reply = site.change("/", small, "include", false).await;
    assert_eq!(reply.location, "/admin/files/", "{}", reply.text);
    site.step().await;

    let list = site.page("/admin/mirrors?state=blocked").await;
    for expected in [
        r#"<a href="/admin/files/f">/f</a>"#,
        "<td>small</td><td>copy</td><td class=\"warn\">blocked</td>",
        "nothing stored yet",
        "blocked (1)</strong>",
    ] {
        assert!(list.contains(expected), "{expected}: {list}");
    }
    let job = site.w.mirrors().jobs(1).await.unwrap()[0].clone();
    assert!(list.contains(&job.detail) && !job.detail.is_empty());
    assert!(
        site.page("/admin/mirrors?state=done")
            .await
            .contains("No jobs here.")
    );

    let url = |action: &str| format!("/admin/mirrors/jobs/{}/{action}", job.id);
    let state = async || site.w.mirrors().jobs(1).await.unwrap()[0].state;
    let no_csrf = site.post(&url("cancel"), "csrf=x".to_owned()).await;
    assert_eq!(no_csrf.status, StatusCode::FORBIDDEN);
    assert_eq!(state().await, JobState::Blocked);
    assert_eq!(site.act(&url("cancel")).await.status, StatusCode::SEE_OTHER);
    assert_eq!(state().await, JobState::Cancelled);
    assert_eq!(site.act(&url("cancel")).await.status, StatusCode::CONFLICT);
    assert_eq!(site.act(&url("retry")).await.status, StatusCode::SEE_OTHER);
    assert_eq!(state().await, JobState::Queued);
    assert_eq!(
        site.act(&url("nonsense")).await.status,
        StatusCode::NOT_FOUND
    );
    let unknown = site.act("/admin/mirrors/jobs/999/retry").await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);

    // Files mirrored at once.
    let set = async |n: &str| {
        let body = format!("csrf={}&workers={n}", site.csrf);
        site.post("/admin/mirrors/workers", body).await.status
    };
    assert_eq!(set("5").await, StatusCode::SEE_OTHER);
    assert_eq!(set("17").await, StatusCode::BAD_REQUEST);
    assert_eq!(site.w.mirrors().workers().await.unwrap(), 5);
}

#[tokio::test]
async fn the_job_list_is_read_page_by_page() {
    let (site, ids) = Site::new(&[("A", 5), ("small", 2)], 1).await;
    for i in 0..51 {
        site.w.put(&format!("/f{i}"), &[1; 10]).await;
    }
    site.w.choose("/", ids[1], Some(Include)).await;
    site.w.mirrors().reconcile(NOW).await.unwrap();
    let first = site.page("/admin/mirrors?state=queued").await;
    let rows = |page: &str| page.matches("<td>small</td>").count();
    assert_eq!(rows(&first), 50);
    let at = first.find("/admin/mirrors?state=queued&").unwrap();
    let next = first[at..at + first[at..].find('"').unwrap()].replace("&#38;", "&");
    let second = site.page(&next.replace("&amp;", "&")).await;
    assert_eq!(rows(&second), 1);
    assert!(!second.contains("Older jobs"));
}

#[tokio::test]
async fn a_repair_is_previewed_and_fills_only_what_is_missing() {
    let (site, ids) = Site::new(&[("A", 5), ("B", 5)], 2).await;
    let version = site.w.put("/f", &[1; 100]).await;
    let root = site.w.roots.path().to_owned();
    let lost = (0..5)
        .flat_map(|i| std::fs::read_dir(root.join(format!("B-{i}/objects"))).unwrap())
        .next()
        .unwrap()
        .unwrap()
        .path();
    if lost.is_dir() {
        std::fs::remove_dir_all(&lost).unwrap();
    } else {
        std::fs::remove_file(&lost).unwrap();
    }
    let page = site
        .page(&format!(
            "/admin/mirrors/repair?path=/&host={}",
            ids[1].get()
        ))
        .await;
    assert!(page.contains("1 that target the host"), "{page}");
    assert!(page.contains("3 objects"), "{page}");
    assert!(site.w.mirrors().jobs(1).await.unwrap().is_empty());
    let reply = site
        .post(
            "/admin/mirrors/repair",
            form(&page, "/admin/mirrors/repair"),
        )
        .await;
    assert_eq!(reply.location, "/admin/files/", "{}", reply.text);
    let list = site.page("/admin/mirrors").await;
    assert!(list.contains("<td>repair</td><td>queued</td>"), "{list}");
    site.step().await;
    assert!(site.w.complete_on(version, ids[1]).await);
    assert_eq!(site.w.objects_on(ids[1]), 3);
}

#[tokio::test]
async fn a_new_host_gets_nothing_until_its_offer_is_confirmed() {
    let (site, _) = Site::new(&[("A", 5)], 1).await;
    let version = site.w.put("/f", &[1; 100]).await;
    let generation = site.w.t().ns.mirror_generation().await.unwrap();
    let body = format!("csrf={}&label=new&failure_domain=local", site.csrf);
    let made = site.post("/admin/hosts", body).await;
    assert_eq!(made.status, StatusCode::SEE_OTHER, "{}", made.text);
    assert_eq!(site.w.t().ns.mirror_generation().await.unwrap(), generation);
    assert!(site.w.mirrors().step(NOW).await.unwrap().is_empty());

    let page = site.page(&made.location).await;
    let at = page.find("/admin/mirrors/preview?").expect("the offer");
    let link = page[at..at + page[at..].find('"').unwrap()].replace("&amp;", "&");
    let preview = site.page(&link).await;
    assert!(preview.contains("mirror to new"), "{preview}");
    assert!(preview.contains("1 files (1 versions"), "{preview}");
    let reply = site
        .post(
            "/admin/mirrors/confirm",
            form(&preview, "/admin/mirrors/confirm"),
        )
        .await;
    assert_eq!(reply.location, "/admin/files/", "{}", reply.text);
    let page = site.page(&made.location).await;
    assert!(!page.contains("/admin/mirrors/preview?"), "{page}");
    site.step().await;
    let new = Registry::new(&site.w.t().store).hosts().await.unwrap()[1].id;
    let jobs = site.w.mirrors().jobs(10).await.unwrap();
    assert_eq!((jobs[0].version, jobs[0].host), (version, new));
}

#[tokio::test]
async fn folder_totals_count_the_whole_subtree_truthfully_or_not_at_all() {
    let (site, ids) = Site::new(&[("A", 5), ("B", 5), ("C", 5)], 2).await;
    let (b, c) = (ids[1], ids[2]);
    let ns = &site.w.t().ns;
    for dir in ["/d", "/d/sub"] {
        ns.create_dir(&p(dir)).await.unwrap();
    }
    site.w.put("/d/f", &[1; 100]).await;
    site.w.put("/d/sub/g", &[1; 50]).await;
    // Its copy on B stays although B is excluded behind the pages' back.
    site.w.put("/d/sub/left", &[1; 10]).await;
    site.w.choose("/d/sub/left", b, Some(Exclude)).await;
    site.w.put("/outside", &[1; 7]).await;
    let Below::Counted(rows) = site.w.mirrors().below(&p("/d")).await.unwrap() else {
        panic!("not counted");
    };
    let got: Vec<_> = rows
        .iter()
        .map(|r| (r.host, r.files, r.bytes, r.complete, r.leftover, r.excludes))
        .collect();
    assert_eq!(
        got,
        [
            (ids[0], 3, 160, 3, 0, 0),
            (b, 2, 150, 2, 1, 1),
            (c, 0, 0, 0, 0, 0)
        ]
    );
    let page = site.page("/admin/files/d").await;
    assert!(
        page.contains("2 of 2 files complete (150 of 150 bytes); 1 not targeted but still"),
        "{page}"
    );
    // The copy on the host that is no target does not count for the file.
    let page = site.page("/admin/files/d/sub").await;
    assert!(
        page.contains("<td>1 of 1 target hosts complete</td>"),
        "{page}"
    );
    let file = site.page("/admin/files/d/sub/left").await;
    assert!(
        file.contains("not a target, but a copy is still here"),
        "{file}"
    );
    // A file is counted alone, and an entry's own choice is not below it.
    let Below::Counted(rows) = site.w.mirrors().below(&p("/d/sub/left")).await.unwrap() else {
        panic!("not counted");
    };
    assert_eq!(
        (rows[0].files, rows[1].leftover, rows[1].excludes),
        (1, 1, 0)
    );

    // One entry more than the limit: said, not half counted.
    let raw = raw_pool(&metadata_path(site.w.t().dir.path())).await;
    let fill = |n: i64, from: i64| {
        format!(
            "WITH RECURSIVE i (n) AS (SELECT {from} UNION ALL SELECT n + 1 FROM i \
             WHERE n + 1 < {from} + {n}) \
             INSERT INTO nodes (parent_id, name, name_key, kind, created_at_ms, modified_at_ms) \
             SELECT (SELECT id FROM nodes WHERE name = 'd'), 'x' || n, 'x' || n, 'directory', \
             0, 0 FROM i"
        )
    };
    let insert = async |sql: String| {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&raw)
            .await
            .unwrap();
    };
    insert(fill(TOTAL_ENTRIES - 4, 0)).await;
    assert!(matches!(
        site.w.mirrors().below(&p("/d")).await.unwrap(),
        Below::Counted(_)
    ));
    insert(fill(1, 100_000)).await;
    raw.close().await;
    assert_eq!(
        site.w.mirrors().below(&p("/d")).await.unwrap(),
        Below::TooLarge
    );
    let page = site.page("/admin/files/d").await;
    assert!(page.contains("too much below it to total"), "{page}");
    assert!(!page.contains("files complete ("));
}

#[tokio::test]
async fn copies_on_unavailable_accounts_are_neither_complete_nor_missing() {
    let mut w = World::new().await;
    for label in ["A", "B"] {
        let host = w.host(label, 5).await;
        w.choose("/", host, Some(Include)).await;
    }
    w.open().await;
    w.put("/f", &[1; 100]).await;
    let b = w.hosts[1].0;
    w.closed = w.accounts(b).to_vec();
    w.restart().await;
    let Below::Counted(rows) = w.mirrors().below(&p("/")).await.unwrap() else {
        panic!("not counted");
    };
    assert_eq!((rows[0].complete, rows[0].away), (1, 0));
    assert_eq!((rows[1].complete, rows[1].away, rows[1].missing), (0, 1, 0));
}

#[tokio::test]
async fn bad_requests_and_impossible_changes_are_refused_with_a_reason() {
    let (site, ids) = Site::new(&[("A", 5)], 1).await;
    // Without accounts: the harness names their folders after the host, and
    // Windows allows no such name.
    let odd = Registry::new(&site.w.t().store)
        .create_host("<b>&", "local")
        .await
        .unwrap();
    let (a, b) = (ids[0].get(), odd.id.get());
    for (query, status) in [
        (format!("path=/&host={a}&choice=maybe"), 400),
        (format!("path=nope&host={a}&choice=include"), 400),
        (format!("path=/missing&host={a}&choice=include"), 404),
        ("path=/&host=99&choice=include".to_owned(), 404),
    ] {
        let reply = site.get(&format!("/admin/mirrors/preview?{query}")).await;
        assert_eq!(reply.status.as_u16(), status, "{query}: {}", reply.text);
    }
    let reply = site.get("/admin/mirrors/repair?path=/&host=99").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    let reply = site.get("/admin/mirrors?state=nope").await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);

    // Labels are escaped; the last target cannot be taken away.
    let page = site
        .page(&format!(
            "/admin/mirrors/preview?path=/&host={b}&choice=include"
        ))
        .await;
    assert!(!page.contains("<b>&"), "{page}");
    let page = site.preview("/", ids[0], "exclude", false).await;
    assert!(page.contains("No host would be left"), "{page}");

    // A browser move that would leave a file without any target host.
    let ns = &site.w.t().ns;
    ns.create_dir(&p("/none")).await.unwrap();
    site.w
        .choose("/none", ids[0], Some(MirrorChoice::Exclude))
        .await;
    let page = site.page("/admin/files/none").await;
    assert!(page.contains("new files are refused"), "{page}");
    site.w.put("/f", &[1; 10]).await;
    let page = site.page("/admin/files/f").await;
    let body = format!("{}&to=/none", form(&page, "/admin/files-do/move"));
    let reply = site.post("/admin/files-do/move", body).await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.text);
    assert!(ns.stat(&p("/f")).await.is_ok());
}

#[tokio::test]
async fn inheriting_starts_or_removes_as_the_parent_says() {
    let (site, ids) = Site::new(&[("A", 5), ("B", 5), ("C", 5)], 2).await;
    let (b, c) = (ids[1], ids[2]);
    site.w.t().ns.create_dir(&p("/d")).await.unwrap();
    site.w.choose("/d", b, Some(Exclude)).await;
    site.w.choose("/d", c, Some(Include)).await;
    site.w.put("/d/f", &[1; 100]).await;
    // The parent targets B and not C.
    let page = site.preview("/d", b, "inherit", false).await;
    assert!(page.contains("no now, yes afterwards"), "{page}");
    let page = site.preview("/d", c, "inherit", false).await;
    assert!(page.contains("yes now, no afterwards"), "{page}");
    assert!(page.contains("Not possible: 1 versions"), "{page}");
}

#[tokio::test]
async fn a_confirmation_sent_twice_takes_effect_once() {
    let (site, ids) = Site::new(&[("A", 5), ("B", 5), ("C", 5)], 3).await;
    let version = site.w.put("/f", &[1; 100]).await;
    let page = site.preview("/f", ids[0], "exclude", false).await;
    let body = form(&page, "/admin/mirrors/confirm");
    let (one, two) = tokio::join!(
        site.post("/admin/mirrors/confirm", body.clone()),
        site.post("/admin/mirrors/confirm", body)
    );
    let mut codes = [one.status.as_u16(), two.status.as_u16()];
    codes.sort_unstable();
    assert_eq!(codes, [303, 409]);
    assert_eq!(site.w.mirrors().jobs(10).await.unwrap().len(), 1);
    site.step().await;
    assert!(!site.w.complete_on(version, ids[0]).await);
    assert!(site.w.complete_on(version, ids[1]).await);
}

#[tokio::test]
async fn a_moved_file_is_mirrored_as_its_new_folder_says() {
    let (site, ids) = Site::new(&[("A", 5), ("B", 5)], 1).await;
    let (a, b) = (ids[0], ids[1]);
    site.w.t().ns.create_dir(&p("/on-b")).await.unwrap();
    site.w.choose("/on-b", b, Some(Include)).await;
    site.w.choose("/on-b", a, Some(Exclude)).await;
    let version = site.w.put("/f", &[1; 100]).await;
    let page = site.page("/admin/files/f").await;
    let body = format!("{}&to=/on-b", form(&page, "/admin/files-do/move"));
    let reply = site.post("/admin/files-do/move", body).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.text);
    site.step().await;
    assert!(site.w.complete_on(version, b).await);
    // The old copy stays until the owner removes it: no scan deletes.
    assert!(site.w.complete_on(version, a).await);
    let file = site.page("/admin/files/on-b/f").await;
    assert!(file.contains("a copy is still here"), "{file}");
    assert_eq!(site.w.read("/on-b/f").await, [1; 100]);
}

/// Text of the audit page.
async fn audit(site: &Site) -> String {
    site.page("/admin/audit").await
}

#[tokio::test]
async fn a_long_host_outage_is_one_alert_that_offers_a_preview() {
    let (site, ids) = Site::build(&[("A", 5), ("B", 5)], 2, true).await;
    let (w, clock) = (&site.w, site.w.clock.as_ref().unwrap());
    let page = site.page("/admin/status").await;
    assert!(page.contains("<p class=\"note\">None.</p>"), "{page}");
    assert!(!site.page("/admin/").await.contains("outages"));
    for &account in w.accounts(ids[0]) {
        w.faults[&account].set(Condition::Unavailable, None);
        for _ in 0..5 {
            let _ = w.health().check(account).await;
        }
    }
    w.mirrors().update_incidents(NOW).await.unwrap();
    let page = site.page("/admin/status").await;
    assert_eq!(page.matches("(whole host)").count(), 1);
    assert!(page.contains("all 5 accounts: does not answer"));
    assert!(!page.contains("Preview a repair"), "not long yet");
    assert!(site.page("/admin/").await.contains("1 outages now"));

    clock.advance(std::time::Duration::from_secs(24 * 3600));
    let later = NOW + 24 * 3600 * 1000;
    assert_eq!(w.mirrors().update_incidents(later).await.unwrap().len(), 1);
    let page = site.page("/admin/status").await;
    let href = format!("/admin/mirrors/repair?path=%2F&amp;host={}", ids[0].get());
    let escaped = href.replace("&amp;", "&#38;");
    assert!(page.contains(&href) || page.contains(&escaped), "{page}");
    assert!(!page.contains("/lost"), "a whole host is not declared lost");
    let overview = site.page("/admin/").await;
    assert!(overview.contains("1 long outages need a decision"));
    let jobs = w.sql_i64("SELECT COUNT(*) FROM mirror_jobs").await;
    assert_eq!(jobs, 0);
}

#[tokio::test]
async fn an_account_is_drained_through_its_pages() {
    let (site, ids) = Site::build(&[("A", 6), ("B", 5)], 1, false).await;
    site.w.put("/f", &common::data(1_500_000, 1)).await;
    let account = site.w.accounts(ids[0])[0];
    let href = format!("/admin/accounts/{}/drain", account.get());
    let host = site.page(&format!("/admin/hosts/{}", ids[0].get())).await;
    assert!(host.contains(&href) && host.contains(&href.replace("drain", "lost")));

    let preview = site.page(&href).await;
    assert!(preview.contains("Nothing has changed yet"), "{preview}");
    assert_eq!(
        site.post(&href, String::new()).await.status,
        403,
        "no token"
    );
    let reply = site.post(&href, form(&preview, &href)).await;
    assert_eq!(
        (reply.status, &reply.location),
        (StatusCode::SEE_OTHER, &href)
    );
    assert!(site.page(&href).await.contains("moving"));
    let pause = format!("{href}/pause");
    assert_eq!(site.act(&pause).await.location, href);
    assert!(site.page(&href).await.contains("paused"));
    assert_eq!(site.act(&format!("{href}/resume")).await.location, href);
    site.step().await;
    assert!(site.page(&href).await.contains("nothing left to move"));
    assert_eq!(site.act(&format!("{href}/stop")).await.location, href);
    assert!(site.page(&href).await.contains("Nothing has changed yet"));
    assert_eq!(site.act(&pause).await.status, StatusCode::CONFLICT);
    assert_eq!(site.act(&format!("{href}/x")).await.status, 404);
    assert_eq!(site.get("/admin/accounts/999/drain").await.status, 404);

    // No sixth account: refused, with the reason on the page.
    let full = site.w.accounts(ids[1])[0];
    site.change("/", ids[1], "include", false).await;
    site.step().await;
    let href = format!("/admin/accounts/{}/drain", full.get());
    let page = site.page(&href).await;
    assert!(page.contains("Not possible now") && !page.contains("Confirm: drain"));
    assert_eq!(site.act(&href).await.status, StatusCode::CONFLICT);
    let log = audit(&site).await;
    for entry in ["drain started", "drain paused", "drain ended", "A / a0"] {
        assert!(log.contains(entry), "{entry}: {log}");
    }
    assert!(!log.contains(site.cookie.split('=').nth(1).unwrap()));
}

#[tokio::test]
async fn a_loss_is_previewed_declared_and_taken_back() {
    let (site, ids) = Site::build(&[("A", 5)], 1, false).await;
    site.w.put("/f", &common::data(1_500_000, 1)).await;
    let accounts = site.w.accounts(ids[0]).to_vec();
    let registry = Registry::new(&site.w.t().store);
    let lost = |i: usize| format!("/admin/accounts/{}/lost", accounts[i].get());
    for i in 0..2 {
        let page = site.page(&lost(i)).await;
        assert!(page.contains("0 file versions</dd>"), "{page}");
        let reply = site.post(&lost(i), form(&page, &lost(i))).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.text);
    }
    // The third would take the file with it, and the page names it.
    let page = site.page(&lost(2)).await;
    assert!(page.contains("1 file versions</dd>") && page.contains("<li>/f (version"));
    assert_eq!(site.act(&lost(2)).await.status, StatusCode::BAD_REQUEST);
    let back = format!("/admin/accounts/{}/returned", accounts[0].get());
    let reply = site.act(&back).await;
    assert_eq!(reply.location, format!("/admin/hosts/{}", ids[0].get()));
    assert!(
        site.w.pool().backends().get(accounts[0]).is_some(),
        "opened"
    );
    let state = registry.account(accounts[0]).await.unwrap().lifecycle;
    assert_eq!(state, Lifecycle::Active);
    assert_eq!(site.act(&back).await.status, StatusCode::CONFLICT);
    // The lost account's own page offers the way back.
    let progress = site.get(&lost(1)).await.location;
    assert!(site.page(&progress).await.contains("The account is back"));
    // Not what the page showed: refused.
    let wrong = format!("csrf={}&token={}", site.csrf, "0".repeat(64));
    assert_eq!(
        site.post(&lost(2), wrong).await.status,
        StatusCode::CONFLICT
    );
    let state = registry.account(accounts[2]).await.unwrap().lifecycle;
    assert_eq!(state, Lifecycle::Active);
}

#[tokio::test]
async fn settings_are_checked_together_and_deletions_allowed_by_hand() {
    let (mut site, _) = Site::new(&[("A", 5)], 1).await;
    let m = site.w.mirrors();
    let save = |scrub: &str, grace: &str, alert: &str| {
        let body = format!(
            "csrf={}&scrub_days={scrub}&grace_days={grace}&alert_hours={alert}",
            site.csrf
        );
        site.post("/admin/settings", body)
    };
    for bad in [("60", "0", "24"), ("60", "7", "721"), ("x", "7", "24")] {
        let status = save(bad.0, bad.1, bad.2).await.status;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad:?}");
    }
    assert_eq!(m.scrub_days().await.unwrap(), 30, "nothing was stored");
    let reply = save("60", "14", "48").await;
    assert_eq!(reply.location, "/admin/settings");
    let stored = (
        m.scrub_days().await.unwrap(),
        m.grace_days().await.unwrap(),
        m.alert_hours().await.unwrap(),
    );
    assert_eq!(stored, (60, 14, 48));

    let allow = "/admin/settings/allow-deletions";
    assert!(!site.page("/admin/settings").await.contains(allow));
    let sql = raw_pool(&metadata_path(site.w.t().dir.path())).await;
    sqlx::query(
        "INSERT INTO restores (restored_at_ms, checkpoint_seq, highest_seen_seq) VALUES (1, 4, 4)",
    )
    .execute(&sql)
    .await
    .unwrap();
    // A restore ends every session.
    assert_eq!(site.get("/admin/settings").await.location, "/login");
    site.sign_in().await;
    let m = site.w.mirrors();
    assert!(site.page("/admin/settings").await.contains(allow));
    assert!(m.reclamation_held().await.unwrap());
    assert_eq!(site.act(allow).await.location, "/admin/settings");
    assert!(!m.reclamation_held().await.unwrap());
    let log = audit(&site).await;
    for entry in ["checkpoint 4", "deletions allowed after a restore"] {
        assert!(log.contains(entry), "{entry}");
    }
}

#[tokio::test]
async fn the_audit_log_is_read_page_by_page() {
    let (site, _) = Site::new(&[("A", 1)], 1).await;
    let sql = raw_pool(&metadata_path(site.w.t().dir.path())).await;
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 150) \
         INSERT INTO audit_log (action, subject) SELECT 'test', '<b>' || i || '.' FROM n",
    )
    .execute(&sql)
    .await
    .unwrap();
    let first = audit(&site).await;
    assert!(first.contains("150.") && first.contains(">Older entries<"));
    assert!(!first.contains("<b>"), "labels are escaped");
    let next = first.split("/admin/audit?before=").nth(1).unwrap();
    let next = next.split_once('"').unwrap().0;
    let second = site.page(&format!("/admin/audit?before={next}")).await;
    assert!(second.contains("50.</td>") && second.contains("host added"));
    assert!(!second.contains("Older entries"));
}

#[tokio::test]
async fn the_metrics_page_counts_the_pool_and_the_requests() {
    let (site, ids) = Site::build(&[("A", 5), ("B", 5)], 2, true).await;
    let w = &site.w;
    w.t().ns.create_dir(&p("/d")).await.unwrap();
    w.put("/d/f", &[1; 1000]).await;
    w.put("/d/f", &[1; 700]).await;
    w.put("/g", &[1; 50]).await;
    w.sql_i64("UPDATE shard_objects SET damage = 'missing' WHERE rowid = 1 RETURNING 1")
        .await;
    let figures = w.mirrors().figures().await.unwrap();
    assert_eq!((figures.files, figures.bytes), (2, 750));
    assert_eq!(figures.accounts.len(), 10);
    assert_eq!(figures.accounts[0].account, w.accounts(ids[0])[0]);
    // Three versions of one stripe with three shards on two hosts each.
    assert_eq!(figures.accounts.iter().map(|a| a.objects).sum::<u64>(), 18);
    assert_eq!(figures.accounts.iter().map(|a| a.damaged).sum::<u64>(), 1);
    let stored = w.sql_i64("SELECT SUM(object_len) FROM shard_objects").await;
    let counted: u64 = figures.accounts.iter().map(|a| a.bytes).sum();
    assert_eq!(counted, u64::try_from(stored).unwrap());

    let count = |page: &str| {
        let (_, rest) = page
            .split_once("Requests answered since the start</td><td class=\"num\">")
            .unwrap();
        rest.split_once('<').unwrap().0.parse::<u64>().unwrap()
    };
    let before = count(&site.page("/admin/metrics").await);
    let page = site.page("/admin/metrics").await;
    assert_eq!(count(&page), before + 1);
    assert!(
        page.contains("<td>Bytes in files</td><td class=\"num\">750</td>"),
        "{page}"
    );
    assert!(page.contains("class=\"num warn\">1</td>"), "{page}");
}
