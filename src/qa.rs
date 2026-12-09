//! Browser QA: load a draft course in headless Chromium and see what a
//! visitor would hit.
//!
//! - Chromium's own sandbox stays on (chromiumoxide's default). It runs
//!   model-written code, so never add --no-sandbox.
//! - Every request is intercepted. Drafts are served from memory at a fake
//!   origin, so no draft is ever served on a port; the pinned CDN paths and
//!   the paper's own arXiv figures pass; everything else (GA included, so QA
//!   isn't a visit) fails and is recorded.
//! - Each lab is tested on a page of its own, so a hang or an error is pinned
//!   on the right lab, then the full page is checked for page-level errors,
//!   KaTeX errors and overflow at phone width.
//! - Each lab is also loaded afresh at phone width, where its frame is about
//!   330 px wide instead of 700. Failing to start or freezing there fails
//!   the lab; canvas text that runs off its canvas or onto other text is a
//!   note (`LabReport::phone`), which a build sends to the lesson's repair
//!   but never drops a lab for. A republish prints it; with `--fix` it has
//!   the lab written again (main.rs).
//! - Runs take turns (one browser at a time), and the browser exits after
//!   each run, so nothing stays resident.

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::cdp::browser_protocol::emulation::SetDeviceMetricsOverrideParams;
use chromiumoxide::cdp::browser_protocol::fetch::{
    ContinueRequestParams, EventRequestPaused, FailRequestParams, FulfillRequestParams, HeaderEntry,
};
use chromiumoxide::cdp::browser_protocol::network::ErrorReason;
use chromiumoxide::cdp::browser_protocol::page::CaptureScreenshotFormat;
use chromiumoxide::cdp::js_protocol::runtime::{EvaluateParams, EventConsoleApiCalled, EventExceptionThrown};
use chromiumoxide::page::ScreenshotParams;
use chromiumoxide::Page;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

pub const ORIGIN: &str = "https://qa.paper-bro.invalid";

/// The phone a lab and the page are checked at, in CSS px: a common size.
const PHONE: (i64, i64) = (390, 844);

/// One browser at a time, across every job.
static TURN: AsyncMutex<()> = AsyncMutex::const_new(());

/// Each run's browser profile lives in a fresh temp directory with this
/// prefix, removed when the run ends.
const PROFILE_PREFIX: &str = "paper-bro-qa-";

/// Remove profiles a previous process left behind: stopped mid-QA, it never
/// got to remove its own. A run takes a minute or two, so anything older
/// than an hour can't be a live one.
pub fn remove_stale_profiles() -> usize {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else { return 0 };
    let mut removed = 0;
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(PROFILE_PREFIX) {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(3600));
        if stale && std::fs::remove_dir_all(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LabReport {
    pub lesson: usize,
    pub ok: bool,
    pub problems: Vec<String>,
    /// Canvas text that runs off its canvas or onto other text at phone
    /// width. Not a failure: `ok` doesn't count it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub phone: Vec<String>,
    /// How much canvas text those notes are about, counted in full where a
    /// note shows a few: each text past its canvas's edge, and each pair
    /// drawn over each other.
    #[serde(default)]
    pub phone_misplaced: usize,
    /// Whether that check ran to the end: if it didn't, an empty `phone`
    /// says nothing about the lab.
    #[serde(default)]
    pub phone_measured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screenshot_jpeg_b64: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Report {
    pub page_problems: Vec<String>,
    pub labs: Vec<LabReport>,
    /// Formulas that read like a sentence (course::reads_like_prose), also
    /// listed in `page_problems`, kept here so a build can send each to the
    /// lesson or quiz question it came from.
    #[serde(default)]
    pub odd_math: Vec<OddMath>,
}

/// A formula that reads like a sentence, and where it is: `l3` for lesson 3,
/// `quiz 8` for quiz question 8, or another part of the page.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OddMath {
    pub place: String,
    pub tex: String,
}

impl OddMath {
    fn problem(&self) -> String {
        let place = match (self.place.strip_prefix('l').and_then(|n| n.parse::<usize>().ok()), self.place.strip_prefix("quiz ")) {
            (Some(n), _) => format!("in lesson {n}"),
            (_, Some(n)) => format!("in quiz question {n}"),
            _ => "on the page".to_string(),
        };
        let tex: String = self.tex.chars().take(120).collect();
        format!("math {place} that reads like a sentence (money written with $, or a bare %): {tex}")
    }
}

impl Report {
    pub fn lab(&self, lesson: usize) -> Option<&LabReport> {
        self.labs.iter().find(|l| l.lesson == lesson)
    }
}

/// `pages` maps a path under ORIGIN to its HTML. `allowed` are URL prefixes
/// that may load from the network.
struct Served {
    pages: HashMap<String, String>,
    allowed: Vec<String>,
    blocked: Mutex<Vec<String>>,
}

pub struct Input<'a> {
    pub course_html: String,
    /// `(lesson number from 1, page html)` for each lab to test.
    pub lab_pages: Vec<(usize, String)>,
    pub figure_prefix: Option<String>,
    pub chrome: &'a Path,
    pub screenshots: bool,
}

pub async fn run(input: Input<'_>) -> Result<Report> {
    let _turn = TURN.lock().await;
    let mut pages = HashMap::new();
    pages.insert(format!("{ORIGIN}/course"), input.course_html.clone());
    for (n, html) in &input.lab_pages {
        pages.insert(format!("{ORIGIN}/lab/{n}"), html.clone());
    }
    let mut allowed = vec![
        "https://cdn.jsdelivr.net/npm/katex@0.16.47/".to_string(),
        "https://cdn.jsdelivr.net/npm/@fontsource/".to_string(),
    ];
    allowed.extend(input.figure_prefix.clone());
    let served = Arc::new(Served { pages, allowed, blocked: Mutex::new(Vec::new()) });

    let mut report = Report::default();
    let mut session = Session::launch(input.chrome).await?;
    let mut any_hung = false;
    for (n, _) in &input.lab_pages {
        let (lab, hung) = check_lab(&session.browser, &served, *n, input.screenshots).await?;
        report.labs.push(lab);
        if hung {
            // A frozen renderer can be reused by the next page, so start over
            // with a fresh browser for whatever is left.
            any_hung = true;
            session.close().await;
            session = Session::launch(input.chrome).await?;
        }
    }
    if any_hung {
        report.page_problems = vec!["the full-page check was skipped because a lab hangs".into()];
    } else {
        (report.page_problems, report.odd_math) = check_course(&session.browser, &served).await?;
    }
    session.close().await;
    // Anything an earlier run still left behind is cleared here too, so
    // leftovers never pile up between restarts.
    remove_stale_profiles();
    let blocked = served.blocked.lock().unwrap().clone();
    for url in blocked {
        report.page_problems.push(format!("blocked a request to {url}"));
    }
    Ok(report)
}

struct Session {
    browser: Browser,
    pump: tokio::task::JoinHandle<()>,
    profile: std::path::PathBuf,
}

impl Session {
    async fn launch(chrome: &Path) -> Result<Self> {
        let profile = std::env::temp_dir().join(format!("{PROFILE_PREFIX}{}-{}", std::process::id(), fastrand::u64(..)));
        let config = BrowserConfig::builder()
            .chrome_executable(chrome)
            .user_data_dir(&profile)
            .enable_request_intercept()
            .disable_cache()
            .window_size(1280, 900)
            .viewport(None)
            .launch_timeout(Duration::from_secs(30))
            .request_timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| anyhow!("browser config: {e}"))?;
        let (browser, mut handler) = Browser::launch(config).await.context("launching chrome-headless-shell")?;
        let pump = tokio::spawn(async move { while handler.next().await.is_some() {} });
        Ok(Self { browser, pump, profile })
    }

    async fn close(mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(5), self.browser.close()).await;
        let _ = self.browser.kill().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), self.browser.wait()).await;
        self.pump.abort();
        // Chrome's helper processes can outlive the main one by a moment and
        // recreate files in the profile, so try again after a pause.
        for _ in 0..3 {
            let _ = std::fs::remove_dir_all(&self.profile);
            if !self.profile.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

/// A fresh page wired to the interception rules, recording page errors.
async fn open(browser: &Browser, served: &Arc<Served>) -> Result<(Page, Arc<Mutex<Vec<String>>>)> {
    let page = browser.new_page("about:blank").await?;
    let errors = Arc::new(Mutex::new(Vec::new()));

    let mut paused = page.event_listener::<EventRequestPaused>().await?;
    let (p, s) = (page.clone(), served.clone());
    tokio::spawn(async move {
        while let Some(ev) = paused.next().await {
            let url = ev.request.url.clone();
            let id = ev.request_id.clone();
            log::debug!("qa request {url}");
            let outcome = if let Some(html) = s.pages.get(&url) {
                let headers = vec![HeaderEntry::new("Content-Type", "text/html; charset=utf-8")];
                p.execute(
                    FulfillRequestParams::builder()
                        .request_id(id)
                        .response_code(200)
                        .response_headers(headers)
                        .body(BASE64_STANDARD.encode(html))
                        .build()
                        .unwrap(),
                )
                .await
                .map(|_| ())
            } else if url == format!("{ORIGIN}/paper-bro/api/lab-errors") {
                p.execute(FulfillRequestParams::builder().request_id(id).response_code(204).build().unwrap())
                    .await
                    .map(|_| ())
            } else if s.allowed.iter().any(|a| url.starts_with(a)) {
                p.execute(ContinueRequestParams::new(id)).await.map(|_| ())
            } else {
                let quiet = url.contains("googletagmanager.com") || url.contains("google-analytics.com");
                if !quiet {
                    s.blocked.lock().unwrap().push(url.chars().take(160).collect());
                }
                p.execute(FailRequestParams::new(id, ErrorReason::BlockedByClient)).await.map(|_| ())
            };
            if let Err(e) = outcome {
                log::debug!("interception reply failed for {url}: {e}");
            }
        }
    });

    let mut exceptions = page.event_listener::<EventExceptionThrown>().await?;
    let e1 = errors.clone();
    tokio::spawn(async move {
        while let Some(ev) = exceptions.next().await {
            let d = &ev.exception_details;
            let msg = d.exception.as_ref().and_then(|x| x.description.clone()).unwrap_or_else(|| d.text.clone());
            e1.lock().unwrap().push(format!("uncaught: {}", msg.lines().next().unwrap_or("")));
        }
    });
    let mut console = page.event_listener::<EventConsoleApiCalled>().await?;
    let e2 = errors.clone();
    tokio::spawn(async move {
        while let Some(ev) = console.next().await {
            let kind = format!("{:?}", ev.r#type).to_ascii_lowercase();
            if kind == "error" || kind == "assert" {
                let text: Vec<String> = ev
                    .args
                    .iter()
                    .map(|a| a.value.as_ref().map(|v| v.to_string()).or(a.description.clone()).unwrap_or_default())
                    .collect();
                e2.lock().unwrap().push(format!("console.error: {}", text.join(" ")));
            }
        }
    });
    Ok((page, errors))
}

async fn eval(page: &Page, js: &str, wait: Duration) -> Result<Value> {
    let params = EvaluateParams::builder()
        .expression(js)
        .await_promise(true)
        .return_by_value(true)
        .build()
        .map_err(|e| anyhow!("{e}"))?;
    let res = tokio::time::timeout(wait, page.evaluate_expression(params))
        .await
        .map_err(|_| anyhow!("timed out after {wait:?}"))??;
    Ok(res.into_value::<Value>().unwrap_or(Value::Null))
}

/// Poll until the runtime says every lab has reported in.
async fn wait_ready(page: &Page, limit: Duration) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < limit {
        if let Ok(Value::Bool(true)) = eval(page, "!!(window.__pbQa && window.__pbQa.ready)", Duration::from_secs(3)).await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    false
}

/// The lab's report, and whether it froze the renderer.
async fn check_lab(browser: &Browser, served: &Arc<Served>, n: usize, screenshots: bool) -> Result<(LabReport, bool)> {
    log::debug!("qa lab {n}: open");
    let (page, errors) = open(browser, served).await?;
    log::debug!("qa lab {n}: goto");
    let mut r = LabReport { lesson: n, ok: false, ..Default::default() };
    let nav = tokio::time::timeout(Duration::from_secs(20), page.goto(format!("{ORIGIN}/lab/{n}"))).await;
    if !matches!(nav, Ok(Ok(_))) {
        r.problems.push("the lab page didn't finish loading (it may hang on load)".into());
        return Ok((r, true));
    }
    log::debug!("qa lab {n}: loaded");
    let mut hung = false;
    if !wait_ready(&page, Duration::from_secs(18)).await {
        // The runtime gives up on a silent lab after 15 s by itself, so no
        // answer at all means the page's own thread is frozen.
        r.problems.push("the lab froze the page while starting (an endless loop?)".into());
        hung = true;
    }
    let state = lab_state(&page, n).await;
    match state["state"].as_str() {
        Some("ready") => {}
        Some("failed") => r.problems.push("the lab threw an error while starting and showed its fallback".into()),
        Some("silent") | Some("loading") => r.problems.push("the lab never started (hung, or a syntax error)".into()),
        _ => r.problems.push("the lab didn't load at all".into()),
    }
    for e in state["errors"].as_array().into_iter().flatten() {
        r.problems.push(format!("error: {}", e.as_str().unwrap_or("")));
    }
    if state["state"].as_str() == Some("ready") {
        match eval(&page, &format!("window.__pbQa.selftest('l{n}').then(r => JSON.stringify(r))"), Duration::from_secs(25)).await {
            Err(_) => {
                r.problems.push("the lab froze while its controls were being used (an endless loop?)".into());
                hung = true;
            }
            Ok(v) => {
                let t: Value = v.as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null);
                let known: Vec<String> = state["errors"].as_array().into_iter().flatten().filter_map(|e| e.as_str().map(String::from)).collect();
                for e in t["errors"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    if !known.iter().any(|k| k == e) {
                        r.problems.push(format!("error while using the controls: {e}"));
                    }
                }
                if let Some(b) = t["blank"].as_array().filter(|b| !b.is_empty()) {
                    r.problems.push(format!("{} of {} canvases stayed blank", b.len(), t["canvases"]));
                }
                if let Some(sh) = t["shrunk"].as_array().filter(|s| !s.is_empty()) {
                    r.problems.push(format!("{} canvas(es) kept shrinking while the controls were used", sh.len()));
                }
                if t["responsive"] == Value::Bool(false) {
                    r.problems.push(format!("moving the {} controls changed nothing on screen", t["controls"]));
                }
                if t["controls"] == Value::from(0) {
                    r.problems.push("the lab has no controls to interact with".into());
                }
                for b in t["badText"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    r.problems.push(format!("shows '{b}' on screen"));
                }
            }
        }
        if screenshots && !hung {
            let params = ScreenshotParams::builder().format(CaptureScreenshotFormat::Jpeg).quality(70).full_page(true).build();
            if let Ok(Ok(bytes)) = tokio::time::timeout(Duration::from_secs(15), page.screenshot(params)).await {
                r.screenshot_jpeg_b64 = Some(BASE64_STANDARD.encode(bytes));
            }
        }
    }
    for e in errors.lock().unwrap().iter() {
        r.problems.push(e.clone());
    }
    if !hung {
        let _ = tokio::time::timeout(Duration::from_secs(5), page.close()).await;
        if state["state"].as_str() == Some("ready") {
            hung = check_phone(browser, served, n, &mut r).await?;
        }
    }
    r.ok = r.problems.is_empty();
    Ok((r, hung))
}

/// What the runtime knows of lab `n`: its state and the errors it reported.
async fn lab_state(page: &Page, n: usize) -> Value {
    eval(page, &format!("JSON.stringify(window.__pbQa.labs.l{n} || null)"), Duration::from_secs(5))
        .await
        .ok()
        .and_then(|v| v.as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()))
        .unwrap_or(Value::Null)
}

/// Lab `n` loaded again, fresh, at phone width, as a phone first shows it.
/// Failing to start there, freezing, or an error not seen on the computer
/// goes in `problems`, as it would there; canvas text off its canvas or over
/// other text goes in `phone`. Returns whether the lab froze the renderer.
async fn check_phone(browser: &Browser, served: &Arc<Served>, n: usize, r: &mut LabReport) -> Result<bool> {
    let (page, errors) = open(browser, served).await?;
    if let Err(e) = page.execute(SetDeviceMetricsOverrideParams::new(PHONE.0, PHONE.1, 2.0, true)).await {
        log::warn!("qa lab {n}: no phone-width check, the browser wouldn't emulate a phone: {e}");
        let _ = tokio::time::timeout(Duration::from_secs(5), page.close()).await;
        return Ok(false);
    }
    let nav = tokio::time::timeout(Duration::from_secs(20), page.goto(format!("{ORIGIN}/lab/{n}"))).await;
    if !matches!(nav, Ok(Ok(_))) {
        r.problems.push("at phone width, the lab page didn't finish loading (it may hang on load)".into());
        return Ok(true);
    }
    if !wait_ready(&page, Duration::from_secs(18)).await {
        r.problems.push("at phone width, the lab froze the page while starting (an endless loop?)".into());
        return Ok(true);
    }
    let state = lab_state(&page, n).await;
    let mut hung = false;
    match state["state"].as_str() {
        Some("ready") => {
            // A lab that animates in has drawn its first state by now.
            tokio::time::sleep(Duration::from_millis(600)).await;
            match eval(&page, &format!("window.__pbQa.texts('l{n}').then(r => JSON.stringify(r))"), Duration::from_secs(10)).await {
                Err(_) => {
                    r.problems.push("at phone width, the lab stopped responding (an endless loop?)".into());
                    hung = true;
                }
                Ok(v) => match phone_texts(&v.as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null)) {
                    Ok((notes, misplaced)) => {
                        r.phone = notes;
                        r.phone_misplaced = misplaced;
                        r.phone_measured = true;
                    }
                    Err(why) => log::warn!("qa lab {n}: {why}"),
                },
            }
        }
        Some("failed") => r.problems.push("at phone width, the lab threw an error while starting and showed its fallback".into()),
        _ => r.problems.push("at phone width, the lab never started (hung, or a syntax error)".into()),
    }
    // An error the computer's run reported already is not reported twice.
    let known = |p: &[String], e: &str| p.iter().any(|q| q == e || q.ends_with(&format!(": {e}")));
    let lab_errors: Vec<String> = state["errors"].as_array().into_iter().flatten().filter_map(|e| e.as_str().map(String::from)).collect();
    for e in lab_errors {
        if !known(&r.problems, &e) {
            r.problems.push(format!("error at phone width: {e}"));
        }
    }
    let page_errors = errors.lock().unwrap().clone();
    for e in page_errors {
        if !known(&r.problems, &e) {
            r.problems.push(format!("at phone width, {e}"));
        }
    }
    if !hung {
        let _ = tokio::time::timeout(Duration::from_secs(5), page.close()).await;
    }
    Ok(hung)
}

/// What the canvas text check at phone width means: one note per canvas and
/// kind, text off the canvas or over other text, with a few examples each;
/// and how much text the notes are about in all. Err when the check
/// couldn't run, which is QA's problem, not the lab's.
fn phone_texts(v: &Value) -> Result<(Vec<String>, usize), String> {
    // The text, ids and error are the lab's own, and a note is printed to a
    // terminal (republish) and put in a prompt: control characters are written out.
    let printable = |s: &str| s.chars().map(|c| if c.is_control() { c.escape_default().to_string() } else { c.to_string() }).collect::<String>();
    if v.is_null() {
        return Err("the canvas text check returned no result".into());
    }
    if let Some(e) = v["error"].as_str() {
        return Err(format!("the canvas text check failed: {}", printable(&e.chars().take(200).collect::<String>())));
    }
    let found = v["found"].as_array().ok_or("the canvas text check returned no list")?;
    let total = v["canvases"].as_u64().unwrap_or(0);
    let quote = |s: &Value| format!("\"{}\"", printable(s.as_str().unwrap_or("")));
    let more = |shown: usize, all: usize| if all > shown { format!(", and {} more", all - shown) } else { String::new() };
    // Numbers are read as numbers, so nothing else in their place is printed.
    let int = |v: &Value| v.as_i64().unwrap_or(0);
    // A count is never below the examples shown with it, and goes in only with
    // them, so the notes always account for the total. The lab can send the
    // numbers too, so the total stops at the largest usize rather than wrap.
    let count = |v: &Value, shown: usize| (v.as_u64().unwrap_or(0) as usize).max(shown);
    let (mut out, mut misplaced) = (Vec::new(), 0usize);
    for c in found {
        let name = match c["id"].as_str().filter(|id| !id.is_empty()) {
            Some(id) => format!("the canvas #{}", printable(id)),
            None => format!("canvas {} of {total}", int(&c["n"])),
        };
        let lead = format!("at phone width {name} is {} px wide", int(&c["width"]));
        let off: Vec<String> = c["off"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| format!("{} (x {} to {} px)", quote(&t["text"]), int(&t["from"]), int(&t["to"])))
            .collect();
        let off_n = count(&c["offN"], off.len());
        if !off.is_empty() {
            out.push(format!("{lead}, and this text runs past its edge: {}{}", off.join(", "), more(off.len(), off_n)));
            misplaced = misplaced.saturating_add(off_n);
        }
        let hit: Vec<String> = c["hit"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| format!("{} over {}", quote(&p[1]), quote(&p[0])))
            .collect();
        let hit_n = count(&c["hitN"], hit.len());
        if !hit.is_empty() {
            out.push(format!("{lead}, and text is drawn over other text: {}{}", hit.join(", "), more(hit.len(), hit_n)));
            misplaced = misplaced.saturating_add(hit_n);
        }
    }
    Ok((out, misplaced))
}

/// What the figure check's result means for the page. A check that could not
/// run is a problem too: it must never read as "all clear", or a republish
/// would publish figures nobody looked at.
fn figure_problems(result: Result<Value>) -> Vec<String> {
    match result {
        Ok(Value::Array(bad)) => bad.iter().map(|u| format!("a figure image didn't load: {}", u.as_str().unwrap_or(""))).collect(),
        Ok(_) => vec!["the figure check returned no result".into()],
        Err(e) => vec![format!("the figure check couldn't finish: {e}")],
    }
}

/// What a formula check's result means: each formula that reads like a
/// sentence. A check that could not run is a problem in itself, as with figures.
fn odd_math(result: Result<Value>) -> Result<Vec<OddMath>, String> {
    match result {
        Ok(Value::Array(found)) => Ok(found
            .iter()
            .filter_map(|f| Some(OddMath { place: f["place"].as_str()?.to_string(), tex: f["tex"].as_str()?.to_string() }))
            .filter(|m| crate::course::reads_like_prose(&m.tex))
            .collect()),
        Ok(_) => Err("the formula check returned no result".into()),
        Err(e) => Err(format!("the formula check couldn't finish: {e}")),
    }
}

async fn check_course(browser: &Browser, served: &Arc<Served>) -> Result<(Vec<String>, Vec<OddMath>)> {
    let (page, errors) = open(browser, served).await?;
    let mut problems = Vec::new();
    let nav = tokio::time::timeout(Duration::from_secs(30), page.goto(format!("{ORIGIN}/course"))).await;
    if !matches!(nav, Ok(Ok(_))) {
        problems.push("the course page didn't finish loading".into());
        return Ok((problems, Vec::new()));
    }
    wait_ready(&page, Duration::from_secs(20)).await;
    // The page's files from the CDN carry digests (course.rs), and a browser
    // refuses a file that doesn't match without a word to the page: the math
    // stays as source and the fonts fall back. A digest gone wrong, or the CDN
    // serving something else, would otherwise pass unseen.
    let cdn = "(() => {
        const out = [...document.querySelectorAll('link[rel=stylesheet]')].filter(l => !l.sheet).map(l => 'a stylesheet did not load: ' + l.href);
        if (!window.katex || !window.renderMathInElement) out.push('KaTeX did not load');
        return out;
    })()";
    match eval(&page, cdn, Duration::from_secs(5)).await {
        Ok(Value::Array(found)) => problems.extend(found.iter().filter_map(|v| v.as_str().map(String::from))),
        Ok(_) => problems.push("the check of the CDN's files returned no result".into()),
        Err(e) => problems.push(format!("the check of the CDN's files couldn't finish: {e}")),
    }
    // Every formula's TeX, the quiz explanations' included (shell/runtime.js),
    // for the ones that read like a sentence: money written with `$`, which
    // KaTeX renders without an error.
    let odd = match odd_math(eval(&page, "window.__pbQa.formulas()", Duration::from_secs(10)).await) {
        Ok(odd) => odd,
        Err(e) => {
            problems.push(e);
            Vec::new()
        }
    };
    problems.extend(odd.iter().map(OddMath::problem));
    if let Ok(Value::Array(k)) = eval(&page, "window.__pbQa.katexErrors()", Duration::from_secs(5)).await {
        for e in k {
            problems.push(format!("math that KaTeX couldn't render: {}", e.as_str().unwrap_or("")));
        }
    }
    // Figures load from arXiv and lazily, and the page swaps one that fails for an
    // "Open this figure on arXiv" link, so nothing else here would notice. Load
    // them all, wait for each to either show or fall back, and report the ones
    // that did not show.
    let figures = "(async () => {
        const figs = [...document.querySelectorAll('.paper-fig')];
        const img = f => f.querySelector('img');
        const shown = f => { const i = img(f); return !!i && i.complete && i.naturalWidth > 0; };
        figs.forEach(f => { if (img(f)) img(f).loading = 'eager'; });
        for (let t = 0; t < 100 && !figs.every(f => shown(f) || !img(f)); t++) await new Promise(r => setTimeout(r, 100));
        return figs.filter(f => !shown(f)).map(f => { const e = f.querySelector('a, img'); return (e && (e.href || e.src)) || '?'; });
    })()";
    problems.extend(figure_problems(eval(&page, figures, Duration::from_secs(15)).await));
    let phone = SetDeviceMetricsOverrideParams::new(PHONE.0, PHONE.1, 2.0, true);
    if page.execute(phone).await.is_ok() {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Ok(v) = eval(&page, "document.documentElement.scrollWidth - window.innerWidth", Duration::from_secs(5)).await {
            if v.as_f64().unwrap_or(0.0) > 1.0 {
                problems.push(format!("the page scrolls sideways at phone width ({v} px too wide)"));
            }
        }
    }
    for e in errors.lock().unwrap().iter() {
        problems.push(e.clone());
    }
    let _ = tokio::time::timeout(Duration::from_secs(5), page.close()).await;
    Ok((problems, odd))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn failing_figures_are_listed_and_a_clean_check_is_silent() {
        assert!(figure_problems(Ok(json!([]))).is_empty());
        assert_eq!(figure_problems(Ok(json!(["https://x/a.png"]))), ["a figure image didn't load: https://x/a.png"]);
    }

    #[test]
    fn formulas_that_read_like_a_sentence_are_kept_with_their_place() {
        let found = json!([
            {"place": "l3", "tex": "0.80 vs 69.0% at "},
            {"place": "l3", "tex": "10^{-5}"},
            {"place": "quiz 8", "tex": "1.60 beating best single model 75.2% at "},
            {"place": "page", "tex": "60 on a sneaker ad. If the price is "},
        ]);
        let odd = odd_math(Ok(found)).unwrap();
        assert_eq!(odd.iter().map(|m| m.place.as_str()).collect::<Vec<_>>(), ["l3", "quiz 8", "page"]);
        assert_eq!(odd[0].problem(), "math in lesson 3 that reads like a sentence (money written with $, or a bare %): 0.80 vs 69.0% at ");
        assert!(odd[1].problem().starts_with("math in quiz question 8 that"));
        assert!(odd[2].problem().starts_with("math on the page that"));
        assert_eq!(odd_math(Ok(Value::Null)).unwrap_err(), "the formula check returned no result");
    }

    #[test]
    fn canvas_text_at_phone_width_is_one_note_per_canvas_and_kind() {
        let found = json!({"canvases": 3, "found": [
            {"id": "jury", "n": 1, "width": 330, "off": [], "offN": 0, "hit": [["Juror 4", "Juror 5"]], "hitN": 3},
            {"id": "", "n": 2, "width": 330, "off": [{"text": "Δt = 45000 ticks", "from": 286, "to": 374}], "offN": 1, "hit": [], "hitN": 0},
        ]});
        let (notes, misplaced) = phone_texts(&found).unwrap();
        assert_eq!(
            notes,
            [
                "at phone width the canvas #jury is 330 px wide, and text is drawn over other text: \"Juror 5\" over \"Juror 4\", and 2 more",
                "at phone width canvas 2 of 3 is 330 px wide, and this text runs past its edge: \"Δt = 45000 ticks\" (x 286 to 374 px)",
            ]
        );
        // All of it counts, not just the examples: three pairs and one text.
        assert_eq!(misplaced, 4);
        assert_eq!(phone_texts(&json!({"canvases": 2, "found": []})).unwrap(), (vec![], 0));
    }

    #[test]
    fn control_characters_in_a_labs_canvas_text_are_written_out() {
        let found = json!({"canvases": 1, "found": [
            {"id": "c\u{1b}]0;x\u{7}", "n": 1, "width": 330, "off": [{"text": "\u{1b}[2Jgain", "from": 300, "to": 360}], "offN": 1, "hit": [], "hitN": 0},
        ]});
        let (notes, _) = phone_texts(&found).unwrap();
        assert_eq!(notes, ["at phone width the canvas #c\\u{1b}]0;x\\u{7} is 330 px wide, and this text runs past its edge: \"\\u{1b}[2Jgain\" (x 300 to 360 px)"]);
        assert!(!notes[0].chars().any(char::is_control));
        // The lab can send the message itself, with text where the numbers go.
        let spoofed = json!({"canvases": 1, "found": [
            {"id": "", "n": "\u{9b}2J", "width": "\u{9d}0;x", "off": [{"text": "a", "from": "\u{9b}H", "to": -4}], "offN": 1, "hit": [], "hitN": 0},
        ]});
        assert_eq!(phone_texts(&spoofed).unwrap().0, ["at phone width canvas 0 of 1 is 0 px wide, and this text runs past its edge: \"a\" (x 0 to -4 px)"]);
        // Nor does a count below the examples it comes with make the lab look better.
        let shown = json!({"canvases": 1, "found": [{"id": "c", "n": 1, "width": 330, "off": [{"text": "a", "from": 1, "to": 2}], "offN": "0", "hit": [["b", "c"]], "hitN": 0}]});
        assert_eq!(phone_texts(&shown).unwrap().1, 2);
        // Nor a count with no example, which no note would account for.
        let bare = json!({"canvases": 1, "found": [{"id": "c", "n": 1, "width": 330, "off": [], "offN": 5, "hit": [], "hitN": 7}]});
        assert_eq!(phone_texts(&bare).unwrap(), (vec![], 0));
        // And counts that add up past u64 stop at the top instead of
        // wrapping to 0, which would beat every lab (or panic in a debug build).
        let huge = json!({"canvases": 1, "found": [
            {"id": "c", "n": 1, "width": 330, "off": [{"text": "a", "from": 1, "to": 2}], "offN": u64::MAX, "hit": [["b", "c"]], "hitN": 1},
        ]});
        assert_eq!(phone_texts(&huge).unwrap().1, usize::MAX);
    }

    #[test]
    fn a_canvas_text_check_that_could_not_run_is_not_the_labs_problem() {
        assert_eq!(phone_texts(&Value::Null).unwrap_err(), "the canvas text check returned no result");
        assert_eq!(phone_texts(&json!({"error": "TypeError: x"})).unwrap_err(), "the canvas text check failed: TypeError: x");
        // The error is the lab's to send too: its first 200 characters (six
        // before the run of y), written out.
        let said = phone_texts(&json!({"error": format!("\u{1b}]0;x\u{7}{}", "y".repeat(500))})).unwrap_err();
        assert_eq!(said, format!("the canvas text check failed: \\u{{1b}}]0;x\\u{{7}}{}", "y".repeat(194)));
    }

    #[test]
    fn a_figure_check_that_could_not_run_is_a_problem() {
        let timed_out = figure_problems(Err(anyhow!("timed out after 15s")));
        assert_eq!(timed_out, ["the figure check couldn't finish: timed out after 15s"]);
        assert_eq!(figure_problems(Ok(Value::Null)), ["the figure check returned no result"]);
    }
}
