//! The build pipeline: one paper in, one published course out.
//!
//! ingest → outline → lessons (in parallel) → browser QA → review → repair
//! (at most two rounds) → publish, then a post on the Telegram channel if one
//! is set up (telegram.rs). Every stage writes its result to
//! `course_artifacts` before the next starts, so a job that dies (deploy,
//! crash, lost lease) resumes from where it was without paying again.
//!
//! Prompt layout, for a server's automatic prefix cache: every call of a job
//! starts with the same two messages, the shared rules (prompts/system.md)
//! and the paper, and only the last message differs. The paper is therefore
//! billed at the cached rate after the first call. `x-session-affinity`
//! keeps a job's calls on one replica so that cache is likely to be there.

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use regex::Regex;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use crate::app::App;
use crate::arxiv::{self, Meta};
use crate::config::{PdfInput, PdfSettings};
use crate::course::{self, Course, Lesson, Outline, QuizItem, Review};
use crate::db;
use crate::github;
use crate::ingest::{self, Paper, Unsupported};
use crate::llm::{LlmError, Request, Usage};
use crate::pdf;
use crate::qa;
use crate::telegram;

const SYSTEM: &str = include_str!("../prompts/system.md");
const OUTLINE: &str = include_str!("../prompts/outline.md");
const LESSON: &str = include_str!("../prompts/lesson.md");
const REVIEW: &str = include_str!("../prompts/review.md");

/// How long a claimed job is ours without a heartbeat. Short, so a job cut
/// off by a restart is picked up again within a couple of minutes; the
/// heartbeat renews it well before then while the job is alive.
pub const LEASE: Duration = Duration::from_secs(120);
const HEARTBEAT: Duration = Duration::from_secs(30);
const MAX_ATTEMPTS: i32 = 3;
/// How a build waits for GitHub Pages to serve the page it just committed:
/// it asks every `PAGE_POLL`, `PAGE_TRIES` times (15 minutes in all), and only
/// then calls the course ready anyway. Pages usually takes seconds, but one
/// deploy took 5 minutes 40 seconds (2026-11-10), after a 5-minute wait had
/// given up and the course was announced with a link that still gave a 404.
/// The wait holds a worker, so this is as long as it is worth.
const PAGE_POLL: Duration = Duration::from_secs(5);
const PAGE_TRIES: u32 = 180;
/// How long reading a paper's source archive may take once it is downloaded.
/// Real ones take a moment; one that takes longer than this is a paper we
/// can't read, and must not hold a worker. A PDF has a limit of its own
/// (pdf.rs).
const SOURCE_LIMIT: Duration = Duration::from_secs(120);

pub async fn worker(app: Arc<App>, n: usize) {
    log::info!("worker {n} up");
    loop {
        match db::claim(&app.pool, LEASE).await {
            Ok(Some(id)) => process(&app, &id).await,
            // No polling: enqueue wakes us, so Neon can sleep while idle.
            Ok(None) => app.wake.notified().await,
            Err(e) => {
                log::error!("worker {n}: claim failed: {e:#}");
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        }
    }
}

pub async fn process(app: &Arc<App>, id: &str) {
    let _ = app.refresh(id).await;
    // Every start is counted when the course is claimed, and a failure is
    // final at the third. A course started a fourth time never got that far:
    // each start was cut off, by deploys or because building it takes the
    // server down with it. It is not started again by itself.
    let starts = db::attempts(&app.pool, id).await.unwrap_or(0);
    if started_too_often(starts) {
        log::error!("[{id}] started {starts} times without finishing or failing: giving up on it");
        let _ = db::give_up(&app.pool, id, STARTED_TOO_OFTEN).await;
        app.emit(id, "failed", STARTED_TOO_OFTEN).await;
        let _ = app.refresh(id).await;
        return;
    }
    let hb = {
        let (app, id) = (app.clone(), id.to_string());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(HEARTBEAT).await;
                let _ = db::heartbeat(&app.pool, &id, LEASE).await;
            }
        })
    };
    let job = Job { app: app.clone(), id: id.to_string(), usage: Mutex::new(Usage::default()) };
    let result = job.run().await;
    hb.abort();
    if let Err(e) = result {
        let usage = job.usage_json();
        let budget = out_of_credit(&e);
        let unsupported = e.downcast_ref::<Unsupported>().is_some();
        let attempts = db::attempts(&app.pool, id).await.unwrap_or(MAX_ATTEMPTS);
        let retry = budget || (!unsupported && attempts < MAX_ATTEMPTS);
        let shown = visitor_message(&e);
        log::error!("[{id}] attempt {attempts} failed: {e:#}");
        let _ = if budget {
            // Waiting for credit is not a failed try; this gives the attempt back.
            db::hold(&app.pool, id, &shown, &usage).await
        } else {
            db::fail(&app.pool, id, &shown, retry, &usage).await
        };
        // The out-of-credit text already says it retries, and "shortly" would
        // be wrong: the worker sits out the next 15 minutes.
        let note = if retry && !budget { format!("{shown} Trying again shortly.") } else { shown };
        app.emit(id, failure_stage(retry, budget), &note).await;
        if budget {
            // Out of model budget: stop taking jobs for a while.
            tokio::time::sleep(Duration::from_secs(15 * 60)).await;
        } else if retry {
            tokio::time::sleep(Duration::from_secs(20)).await;
        }
        if retry {
            app.wake.notify_one();
        }
    }
    let _ = app.refresh(id).await;
}

/// What a visitor is told when an attempt fails for a reason that is ours and
/// not the paper's. A course that failed with exactly these words is one a
/// visitor may try again an hour later (`web::retry_opens`), so they are
/// written once, here.
pub const GENERIC_FAILURE: &str = "paper-bro hit a problem building this course.";

/// What a visitor is told about a course that `process` will not start
/// again. Not the generic failure, which any visitor may try again in an
/// hour: this one needs a person to look first.
const STARTED_TOO_OFTEN: &str = "paper-bro couldn't finish this course after several tries, and has stopped trying.";

fn started_too_often(starts: i32) -> bool {
    starts > MAX_ATTEMPTS
}

/// What visitors see when the model provider says paper-bro's account is out
/// of credit (a 402). The address is the donation page; the course page
/// turns it into a link and its footer carries the same one
/// (frontend/src/Shell.tsx).
const OUT_OF_CREDIT: &str = "paper-bro has run out of model credit, so this course has to wait. It will keep retrying by itself. If you'd like to help top the credit up, you can donate at https://aero-sg.us.to";

fn out_of_credit(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref::<LlmError>(), Some(LlmError::Budget(_)))
}

fn cut_off(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref::<LlmError>(), Some(LlmError::Cut(_)))
}

/// Ask once more when an answer was cut off at the output limit. For a call
/// the build survives without (`survive`), nothing else would ask again: a
/// lesson that is cut off fails the attempt and is rewritten by the next,
/// but a review that is cut off would just be skipped. Every cut-off seen so
/// far was a loop that did not happen on the next try, so one more is worth
/// its cost; a second cut-off is given up on.
async fn again_if_cut<T, Fut: Future<Output = Result<T>>>(mut ask: impl FnMut() -> Fut) -> Result<T> {
    match ask().await {
        Err(e) if cut_off(&e) => ask().await,
        answer => answer,
    }
}

/// Read an untrusted file off the async threads, for at most `limit`. The
/// work is CPU-bound (a source archive is unpacked and its files joined), so
/// it runs on a blocking thread; a crash in it, or its taking too long, is a paper we can't read,
/// not a failure worth retrying. A thread that runs over cannot be stopped
/// and goes on until it ends, but the job is told and its worker is free.
async fn read_off_thread<T: Send + 'static>(limit: Duration, work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    match tokio::time::timeout(limit, tokio::task::spawn_blocking(work)).await {
        Err(_) => Err(Unsupported("this paper's source took too long to read".into()).into()),
        Ok(Err(_)) => Err(Unsupported("paper-bro couldn't read this paper's source".into()).into()),
        Ok(Ok(read)) => read,
    }
}

/// The paper as the model reads it: arXiv's HTML rendering if there is one,
/// else its e-print (LaTeX source or PDF).
pub async fn read_paper(app: &App, meta: &Meta) -> Result<Paper> {
    match app.arxiv.html(&meta.id, meta.version).await? {
        Some((url, html)) => ingest::from_latexml(&url, &html),
        None => read_source(app, meta).await,
    }
}

/// The paper from its e-print alone, for a caller that has found already
/// that arXiv has no HTML rendering of it.
pub async fn read_source(app: &App, meta: &Meta) -> Result<Paper> {
    match app.arxiv.eprint(&meta.id, meta.version).await? {
        Some(bytes) => read_eprint(bytes, app.cfg.pdf).await,
        None => Err(Unsupported("arXiv has no readable version of this paper".into()).into()),
    }
}

/// Turn a downloaded e-print into a paper. A PDF's pages are drawn, or only
/// counted when the PDF is sent whole, in a process of their own (pdf.rs); a
/// source archive is read here, off the async threads.
pub async fn read_eprint(bytes: Vec<u8>, pdfs: PdfSettings) -> Result<Paper> {
    if pdf::is_pdf(&bytes) {
        return Ok(match pdfs.input {
            PdfInput::Images => ingest::from_pages(pdf::draw_boxed(&bytes, pdfs.max_pages).await?),
            PdfInput::File => ingest::from_pdf(&bytes, pdf::count_boxed(&bytes, pdfs.max_pages).await?),
        });
    }
    read_off_thread(SOURCE_LIMIT, move || ingest::from_eprint(&bytes)).await
}

/// A PDF paper's pages against the current limit. One read under a higher
/// limit comes back from its checkpoint when a build resumes, and is held to
/// the limit the same as a paper read now.
fn check_pages(paper: &Paper, max_pages: usize) -> Result<()> {
    let pages = paper.pdf.as_ref().map_or(paper.pages.len(), |pdf| pdf.pages);
    if pages > max_pages {
        return Err(pdf::too_many_pages(max_pages).into());
    }
    Ok(())
}

/// Whether a paper is in the form PDF_INPUT asks for now: a PDF as pictures
/// of its pages, or whole. A text paper always is. One saved under the other
/// setting, by a build that resumes after the setting changed, is read again:
/// sent whole to a server that reads only part of a PDF, it would be read in
/// part.
fn matches_pdf_input(paper: &Paper, input: PdfInput) -> bool {
    match input {
        PdfInput::Images => paper.pdf.is_none(),
        PdfInput::File => paper.pages.is_empty(),
    }
}

/// A call the build can do without failed: the review, the quiz fix, one
/// lesson's repair. Out of credit is the exception: it holds the course like
/// any other call would, because carrying on would publish the course
/// unreviewed and say nothing. Anything else is survived, and the answer is
/// the private note to leave (`Job::without`): what the course went without,
/// and why. The log does not outlive a deploy, so the note is the only
/// lasting record that a course went out unreviewed or with a lesson unfixed.
fn survive(what: &str, e: anyhow::Error) -> Result<String> {
    if out_of_credit(&e) {
        return Err(e);
    }
    Ok(format!("{what} failed, and the course went on without it: {e:#}"))
}

/// The progress stage a failed attempt is reported under. The course page
/// reads "credit" as "on hold until there is model credit again" and changes
/// its headline to say so (frontend/src/PaperPage.tsx), so keep the two in step.
fn failure_stage(retry: bool, budget: bool) -> &'static str {
    match (budget, retry) {
        (true, _) => "credit",
        (false, true) => "retrying",
        (false, false) => "failed",
    }
}

/// What a visitor is told about a failed attempt. The cause stays in the log:
/// a provider's error can carry account details.
fn visitor_message(e: &anyhow::Error) -> String {
    if out_of_credit(e) {
        OUT_OF_CREDIT.to_string()
    } else if e.downcast_ref::<Unsupported>().is_some() {
        e.to_string()
    } else {
        GENERIC_FAILURE.to_string()
    }
}

struct Job {
    app: Arc<App>,
    id: String,
    usage: Mutex<Usage>,
}

static BANNED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\bfetch\s*\(|XMLHttpRequest|WebSocket|EventSource|sendBeacon|localStorage|sessionStorage|indexedDB|document\.cookie|\beval\s*\(|new\s+Function\b|importScripts|window\.open\s*\(|\btop\.|\bparent\.|\bopener\b|postMessage|\blocation\s*=|location\.(?:href|assign|replace)|\bimport\s*\(",
    )
    .unwrap()
});

/// Banned APIs in a lab. The iframe sandbox and CSP already stop them; this
/// catches a lab that tries, which is either a bug or an injection attempt.
fn banned(lesson: &Lesson) -> Vec<String> {
    let mut hits: Vec<String> = BANNED.find_iter(&lesson.lab_js).map(|m| m.as_str().trim().to_string()).collect();
    hits.dedup();
    hits.into_iter().map(|h| format!("the lab uses `{h}`, which labs may not use")).collect()
}

/// The formulas QA found reading like a sentence in lesson `i` (from 0), as
/// problems for its repair. Money written with `$` is the usual cause.
fn lesson_math(report: &qa::Report, i: usize) -> Vec<String> {
    let place = format!("l{}", i + 1);
    report
        .odd_math
        .iter()
        .filter(|m| m.place == place)
        .map(|m| format!("the page sets this as math, yet it reads like a sentence: «{}». {MONEY}", m.tex))
        .collect()
}

/// The same for the quiz, as findings for its fix.
fn quiz_math(report: &qa::Report) -> Vec<String> {
    report
        .odd_math
        .iter()
        .filter_map(|m| {
            let n = m.place.strip_prefix("quiz ")?;
            Some(format!("question {n}: the page sets this as math, yet it reads like a sentence: «{}». {MONEY}", m.tex))
        })
        .collect()
}

/// How to fix a formula that reads like a sentence.
const MONEY: &str = "Money written with $ signs does that, as KaTeX pairs them: write amounts in words (5 dollars), never with $, and a percent sign in math as \\%.";

/// The message every call of a build starts with: the paper between the
/// markers the system prompt names. For an HTML or LaTeX paper it is text, and
/// its bytes are the cached prompt prefix, so they must not change. For a PDF
/// it is the same markers around the drawn pages (pdf.rs), each an image
/// after a label, in order; or around the PDF itself, attached as a file,
/// when `PDF_INPUT=file` (a server may read only part of one; pdf.rs).
fn paper_message(meta: &Meta, paper: &Paper) -> Value {
    let figures = if paper.figures.is_empty() {
        "This paper has no figures that can be shown.".to_string()
    } else {
        let list: Vec<String> = paper.figures.iter().map(|f| format!("- {}: {}", f.key, f.caption)).collect();
        format!("Figures that can be shown in a lesson (key: caption):\n{}", list.join("\n"))
    };
    let kind = match (paper.kind.as_str(), paper.pages.len(), &paper.pdf) {
        ("html", ..) => "arXiv's HTML rendering, converted to text with $math$".to_string(),
        (_, _, Some(pdf)) => format!("the paper's PDF, all {} pages, attached below", pdf.pages),
        (_, 0, None) => "the LaTeX source".to_string(),
        (_, n, None) => format!("the paper's PDF, all {n} pages, attached below as images in order, each after a label \"[page k]\""),
    };
    let head = format!(
        "<<<PAPER arXiv:{id} version {v}\nTitle: {title}\nAuthors: {authors}\nSource: {kind}\n\n{figures}\n\n",
        id = meta.id,
        v = meta.version,
        title = meta.title,
        authors = meta.authors.join(", "),
    );
    if let Some(pdf) = &paper.pdf {
        let file = json!({"filename": format!("{}.pdf", arxiv::alias(&meta.id)), "file_data": format!("data:application/pdf;base64,{}", pdf.base64)});
        return json!([
            {"type": "text", "text": head},
            {"type": "file", "file": file},
            {"type": "text", "text": "END PAPER>>>"},
        ]);
    }
    if paper.pages.is_empty() {
        return json!(format!("{head}{}\nEND PAPER>>>", paper.text));
    }
    let mut parts = vec![json!({"type": "text", "text": head})];
    for (i, page) in paper.pages.iter().enumerate() {
        parts.push(json!({"type": "text", "text": format!("[page {}]", i + 1)}));
        parts.push(json!({"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{page}")}}));
    }
    parts.push(json!({"type": "text", "text": "END PAPER>>>"}));
    Value::Array(parts)
}

/// The lessons whose labs are tested and repaired. A lab dropped by an earlier
/// attempt stays dropped: its lab page has no lab, so testing it would fail and
/// send the lesson back to the model, which rewrites it and undoes the drop.
fn labs_to_test(lessons: &[Lesson]) -> Vec<usize> {
    (0..lessons.len()).filter(|&i| !lessons[i].lab_dropped).collect()
}

/// The labs browser QA flagged in a finished course, written again with each
/// lesson's prose kept as it is (`republish --fix`). `problems` maps a lesson
/// (from 0) to what QA found in its lab. A rewrite still has to pass QA; one
/// that failed, or that uses a banned API, is an error here, and the caller
/// keeps the lab it had. Also returns what the calls cost.
pub async fn fix_labs(
    app: &Arc<App>,
    meta: &Meta,
    paper: &Paper,
    outline: &Outline,
    lessons: &[Lesson],
    problems: &BTreeMap<usize, Vec<String>>,
) -> (Vec<(usize, Result<Lesson>)>, Value) {
    let job = Job { app: app.clone(), id: meta.id.clone(), usage: Mutex::new(Usage::default()) };
    let paper_msg = paper_message(meta, paper);
    let fixed = futures::stream::iter(problems.iter())
        .map(|(&i, found)| {
            let (job, paper_msg) = (&job, &paper_msg);
            async move {
                let asked: Vec<String> = std::iter::once(LAB_ONLY.to_string()).chain(found.iter().cloned()).collect();
                let rewrite = job.write_lesson(paper_msg, outline, i, Some((&lessons[i], &asked))).await.and_then(|new| {
                    let hits = banned(&new);
                    if hits.is_empty() { Ok(keep_prose(&lessons[i], new)) } else { bail!("{}", hits.join("; ")) }
                });
                (i, rewrite)
            }
        })
        .buffered(6)
        .collect()
        .await;
    (fixed, job.usage_json())
}

/// What a lab-only rewrite is told before QA's findings.
const LAB_ONLY: &str = "only the lab is written again this time: return prose_html, figure and figure_note exactly as they are, and change only the lab";

/// A rewritten lesson with the earlier one's prose and figure: only its lab is new.
fn keep_prose(old: &Lesson, new: Lesson) -> Lesson {
    Lesson { prose_html: old.prose_html.clone(), figure: old.figure.clone(), figure_note: old.figure_note.clone(), ..new }
}

impl Job {
    fn add(&self, u: Usage) {
        self.usage.lock().unwrap().add(&u);
    }

    /// One strict-JSON model call, its cost added to the job's: when it
    /// answers, and when it is cut off at the output limit, whose tokens were
    /// written and billed though the answer was thrown away. The spend guard
    /// counts what is added here.
    async fn ask<T: serde::de::DeserializeOwned>(&self, req: &Request<'_>) -> Result<T> {
        match self.app.llm.json::<T>(req).await {
            Ok((answer, used)) => {
                self.add(used);
                Ok(answer)
            }
            Err(e) => {
                if let Some(used) = e.downcast_ref::<LlmError>().and_then(LlmError::spent) {
                    self.add(used);
                }
                Err(e)
            }
        }
    }

    /// Carry on without something that failed, if the build can (`survive`),
    /// leaving a private note of it.
    async fn without(&self, what: &str, e: anyhow::Error) -> Result<()> {
        let note = survive(what, e)?;
        log::warn!("[{}] {note}", self.id);
        self.note(&note).await;
        Ok(())
    }

    fn usage_json(&self) -> Value {
        serde_json::to_value(*self.usage.lock().unwrap()).unwrap_or_default()
    }

    async fn stage(&self, stage: &str, message: &str) {
        let usage = self.usage_json();
        log::info!("[{}] stage {stage}: {message} (${:.3} so far)", self.id, usage["cost_usd"].as_f64().unwrap_or(0.0));
        let _ = db::set_stage(&self.app.pool, &self.id, stage, &usage).await;
        self.app.emit(&self.id, stage, message).await;
    }

    async fn artifact<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        let body = db::artifact(&self.app.pool, &self.id, key).await.ok()??;
        serde_json::from_str(&body).ok()
    }

    async fn save<T: serde::Serialize>(&self, key: &str, value: &T) -> Result<()> {
        db::put_artifact(&self.app.pool, &self.id, key, &serde_json::to_string(value)?).await
    }

    fn messages(&self, paper_msg: &Value, task: Value) -> Vec<Value> {
        vec![
            json!({"role": "system", "content": SYSTEM}),
            json!({"role": "user", "content": paper_msg}),
            json!({"role": "user", "content": task}),
        ]
    }

    /// The whole build, from reading the paper to publishing the course. A
    /// rerun reads the paper, the outline and the lessons back from an
    /// earlier attempt's checkpoints.
    async fn run(&self) -> Result<()> {
        let app = &self.app;
        let mut meta = db::get_paper(&app.pool, &self.id).await?.context("the paper row is missing")?;
        if let Some(prev) = db::course(&app.pool, &self.id).await? {
            if let Ok(Some(u)) = sqlx::query_scalar::<_, Value>("SELECT usage FROM courses WHERE arxiv_id = $1")
                .bind(&prev.arxiv_id)
                .fetch_optional(&app.pool)
                .await
            {
                if let Ok(u) = serde_json::from_value::<Usage>(u) {
                    *self.usage.lock().unwrap() = u;
                }
            }
        }

        // 1. Read the paper, again if it was saved in a form PDF_INPUT no
        // longer asks for.
        let saved: Option<Paper> = self.artifact("paper").await;
        let paper: Paper = match saved.filter(|p| matches_pdf_input(p, app.cfg.pdf.input)) {
            Some(p) => p,
            None => {
                self.stage("ingest", "Reading the paper from arXiv").await;
                let paper = read_paper(app, &meta).await?;
                db::set_source_kind(&app.pool, &self.id, &paper.kind).await?;
                if !paper.pages.is_empty() {
                    self.note(&format!("the paper is a PDF only: the model reads its {} pages as images", paper.pages.len())).await;
                }
                if let Some(pdf) = &paper.pdf {
                    self.note(&format!("the paper is a PDF only: the model reads the PDF itself, all {} pages", pdf.pages)).await;
                }
                self.save("paper", &paper).await?;
                paper
            }
        };
        check_pages(&paper, app.cfg.pdf.max_pages)?;
        let paper_msg = paper_message(&meta, &paper);

        // 2. Plan.
        let mut outline: Outline = match self.artifact("outline").await {
            Some(o) => o,
            None => {
                self.stage("outline", "Planning the course").await;
                let mut o = self.outline(&paper_msg, &paper, None).await?;
                // A plan whose headline ran off the rails, or that writes money
                // with $ where the page sets math, is written once more, told
                // why, and never saved (course::plan_problems).
                let problems = course::plan_problems(&o);
                if !problems.is_empty() {
                    self.note(&format!("the plan was written again: {}", problems.join("; "))).await;
                    o = self.outline(&paper_msg, &paper, Some(problems.join("; "))).await?;
                    let problems = course::plan_problems(&o);
                    if !problems.is_empty() {
                        bail!("the plan came out broken twice: {}", problems.join("; "));
                    }
                }
                self.save("outline", &o).await?;
                o
            }
        };
        let n = outline.lessons.len();
        self.stage("lessons", &format!("Planned {n} lessons: writing them")).await;

        // 3. Write every lesson, a few at a time.
        let done = Mutex::new(0usize);
        let results: Vec<Result<Lesson>> = futures::stream::iter(0..n)
            .map(|i| {
                let (outline, paper_msg, done) = (&outline, &paper_msg, &done);
                async move {
                    let key = format!("lesson:{:02}", i + 1);
                    if let Some(l) = self.artifact::<Lesson>(&key).await {
                        return Ok(l);
                    }
                    let l = self.write_lesson(paper_msg, outline, i, None).await?;
                    self.save(&key, &l).await?;
                    let k = {
                        let mut d = done.lock().unwrap();
                        *d += 1;
                        *d
                    };
                    self.stage("lessons", &format!("Wrote lesson {} ({k} of {n} done)", i + 1)).await;
                    Ok(l)
                }
            })
            .buffered(6)
            .collect()
            .await;
        let mut lessons: Vec<Lesson> = results.into_iter().collect::<Result<_>>()?;

        // 4-6. Test, review, repair.
        self.stage("qa", "Testing every lab in a real browser").await;
        let all = labs_to_test(&lessons);
        let report = self.qa(&meta, &outline, &lessons, &paper, &all).await?;
        self.stage("review", "A separate reviewer is checking the course against the paper").await;
        let review = match again_if_cut(|| self.review(&paper_msg, &outline, &lessons, &report)).await {
            Ok(r) => Some(r),
            Err(e) => {
                self.without("the review", e).await?;
                None
            }
        };
        let _ = self.save("review:1", &review).await;
        let mut quiz_findings = review.as_ref().map(|r| r.quiz_findings.clone()).unwrap_or_default();
        quiz_findings.extend(quiz_math(&report));
        let mut problems = self.problems(&lessons, &report, review.as_ref(), &all);
        let mut last = report;
        // The quiz is fixed at the start of a round, so the round's browser
        // check sees the fixed quiz too: no fix ships unchecked.
        for round in 1..=2 {
            if problems.is_empty() && quiz_findings.is_empty() {
                break;
            }
            let which: Vec<usize> = problems.keys().copied().collect();
            let list = which.iter().map(|i| (i + 1).to_string()).collect::<Vec<_>>().join(", ");
            let what = match (which.is_empty(), quiz_findings.is_empty()) {
                (false, true) => format!("lesson {list}"),
                (true, _) => "the quiz".to_string(),
                (false, false) => format!("lesson {list} and the quiz"),
            };
            self.stage("repair", &format!("Fixing {what} (round {round} of 2)")).await;
            for (i, p) in &problems {
                log::info!("[{}] repair round {round}, lesson {}: {}", self.id, i + 1, p.join(" || "));
            }
            self.mend_quiz(&paper_msg, &mut outline, &quiz_findings).await?;
            let fixed: Vec<(usize, Result<Lesson>)> = futures::stream::iter(which.clone())
                .map(|i| {
                    let (outline, paper_msg, lessons, problems) = (&outline, &paper_msg, &lessons, &problems);
                    async move {
                        let rewrite = async {
                            let l = self.write_lesson(paper_msg, outline, i, Some((&lessons[i], &problems[&i]))).await?;
                            self.save(&format!("lesson:{:02}", i + 1), &l).await?;
                            Ok(l)
                        };
                        (i, rewrite.await)
                    }
                })
                .buffered(6)
                .collect()
                .await;
            // A rewrite that fails must not cost the attempt: the retry would
            // test and review the whole course again, and pay for the review
            // again. The lesson stays as it was, and so does what was wrong
            // with it, for the next round or the end of the rounds to deal with.
            let mut unfixed = BTreeMap::new();
            for (i, rewrite) in fixed {
                match rewrite {
                    Ok(l) => lessons[i] = l,
                    Err(e) => {
                        self.without(&format!("lesson {}'s repair", i + 1), e).await?;
                        unfixed.insert(i, problems[&i].clone());
                    }
                }
            }
            last = self.qa(&meta, &outline, &lessons, &paper, &which).await?;
            // What the whole page shows (formulas, runaway prose) can be in any
            // lesson, and may show only now: the first check skips the page
            // when a lab hangs. So every lesson with a lab is looked at again,
            // with lab results only from the labs just tested; the quiz too.
            problems = self.problems(&lessons, &last, None, &labs_to_test(&lessons));
            problems.extend(unfixed);
            quiz_findings = quiz_math(&last);
        }
        // Whatever still fails in the browser ships without its lab; the
        // lesson's prose stays. Anything else left over is only logged.
        for (i, p) in &problems {
            let lab_broken = !banned(&lessons[*i]).is_empty() || last.lab(i + 1).is_some_and(|r| !r.ok);
            if lab_broken {
                lessons[*i].lab_dropped = true;
                // Saved, so a later republish leaves the lab out too.
                self.save(&format!("lesson:{:02}", i + 1), &lessons[*i]).await?;
                self.app.emit(&self.id, "repair", &format!("Lesson {} ships without its lab", i + 1)).await;
            }
            let what = if lab_broken { "lab dropped" } else { "open after two rounds" };
            self.note(&format!("lesson {} ({what}): {}", i + 1, p.join("; "))).await;
        }
        if !quiz_findings.is_empty() {
            self.note(&format!("the quiz (open after two rounds): {}", quiz_findings.join("; "))).await;
        }

        // 7. Publish.
        self.stage("publish", "Publishing the course").await;
        // The license is only for the page's footer, so it is looked up here
        // rather than while a visitor waits, and a failed lookup keeps the
        // one we have (if any) instead of failing a finished course.
        match app.arxiv.license(&meta.id).await {
            Ok(Some(license)) => {
                db::set_license(&app.pool, &self.id, &license).await?;
                meta.license = Some(license);
            }
            Ok(None) => {}
            Err(e) => {
                let kept = meta.license.as_deref().unwrap_or("none");
                self.note(&format!("the license lookup failed (stored license: {kept}): {e:#}")).await;
            }
        }
        let cfg = &app.cfg;
        let origin = if cfg.publish { cfg.public_origin.clone() } else { format!("http://{}", cfg.listen) };
        let model = app.llm.model();
        let built = chrono::Utc::now().format("%-d %B %Y").to_string();
        let c = Course {
            meta: &meta,
            outline: &outline,
            lessons: &lessons,
            figures: &paper.figures,
            model: &model,
            built: &built,
        };
        let html = course::assemble(&c, &origin);
        course::check_size(&html)?;
        db::put_artifact(&app.pool, &self.id, "html", &html).await?;
        let alias = arxiv::alias(&self.id);
        let (page_id, url) = if cfg.publish {
            let path = github::page_path(&alias);
            github::commit(&cfg.github, &[(path.clone(), Some(html.as_str()))], &format!("Publish arXiv:{}", self.id)).await?;
            // Pages deploys the commit in a minute or so. Wait, so the course
            // isn't called ready, or announced, while its link is a 404.
            let url = github::page_url(&cfg.github, &alias);
            if !github::wait_until_live(&url, PAGE_POLL, PAGE_TRIES).await {
                let minutes = PAGE_POLL.as_secs() * u64::from(PAGE_TRIES) / 60;
                self.note(&format!("GitHub Pages wasn't serving the page {minutes} minutes after the commit")).await;
            }
            (path, url)
        } else {
            ("preview".to_string(), format!("{origin}/paper-bro/preview/{alias}"))
        };
        let usage = self.usage_json();
        db::finish_ready(&app.pool, &self.id, &page_id, &url, meta.version, &model, &usage).await?;
        db::prune_artifacts(&app.pool, &self.id).await?;
        app.refresh(&self.id).await?;
        let n = |k: &str| usage[k].as_u64().unwrap_or(0);
        self.note(&format!(
            "{} KB, ${:.2}: {} calls, {} prompt tokens ({} cached), {} completion tokens",
            html.len() / 1024,
            usage["cost_usd"].as_f64().unwrap_or(0.0),
            n("calls"),
            n("prompt"),
            n("cached"),
            n("completion"),
        ))
        .await;
        app.emit(&self.id, "ready", "The course is ready").await;
        // Tell the Telegram channel, once. The course is out either way, so a
        // failure here is only noted.
        if cfg.publish {
            let text = telegram::message(&meta, &outline, &lessons, &telegram::link(&cfg.public_origin, &self.id));
            match telegram::announce(app, &self.id, &text).await {
                Ok(Some(m)) => self.note(&format!("announced on Telegram (message {m})")).await,
                Ok(None) => {}
                Err(e) => {
                    log::warn!("{}: the Telegram announcement failed: {e:#}", self.id);
                    self.note(&format!("the Telegram announcement failed: {e:#}")).await;
                }
            }
        }
        Ok(())
    }

    /// An internal note: kept with the course's events for the admin, never
    /// in the public progress feed (web::PRIVATE_STAGES).
    async fn note(&self, message: &str) {
        self.app.emit(&self.id, "notes", message).await;
    }

    /// `rejected` says what was wrong with a plan written before, if any.
    async fn outline(&self, paper_msg: &Value, paper: &Paper, mut rejected: Option<String>) -> Result<Outline> {
        for _ in 0..2 {
            let task = match &rejected {
                None => OUTLINE.to_string(),
                Some(why) => format!("{OUTLINE}\nYour previous plan was rejected: {why}. Return the whole plan again, fixed."),
            };
            let req = Request {
                messages: self.messages(paper_msg, json!(task)),
                effort: "high",
                schema: Some(("course_outline", course::outline_schema())),
                affinity: &self.id,
            };
            let mut o: Outline = self.ask(&req).await?;
            for l in &mut o.lessons {
                if !paper.figures.iter().any(|f| f.key == l.figure) {
                    l.figure.clear();
                }
            }
            match o.validate() {
                Ok(()) => return Ok(o),
                Err(e) => rejected = Some(e),
            }
        }
        bail!("the model couldn't produce a valid course plan: {}", rejected.unwrap_or_default())
    }

    async fn write_lesson(
        &self,
        paper_msg: &Value,
        outline: &Outline,
        i: usize,
        fix: Option<(&Lesson, &Vec<String>)>,
    ) -> Result<Lesson> {
        let plan = &outline.lessons[i];
        let mut task = LESSON
            .replace("{n}", &(i + 1).to_string())
            .replace("{total}", &outline.lessons.len().to_string())
            .replace("{title}", &plan.title)
            .replace("{figure}", &plan.figure)
            .replace("{plan}", &serde_json::to_string_pretty(outline)?);
        if let Some((prev, problems)) = fix {
            task.push_str(&format!(
                "\n# Fix this lesson\n\nYour earlier version is below, with problems found by a separate reviewer and by a real browser. Fix every one, keep what already works, and return the whole lesson again.\n\n<<<PREVIOUS\n{}\nPREVIOUS>>>\n\nProblems:\n{}\n",
                serde_json::to_string_pretty(prev)?,
                problems.iter().map(|p| format!("- {p}")).collect::<Vec<_>>().join("\n")
            ));
        }
        let req = Request {
            messages: self.messages(paper_msg, json!(task)),
            effort: "medium",
            schema: Some(("course_lesson", course::lesson_schema())),
            affinity: &self.id,
        };
        let mut l: Lesson = self.ask(&req).await?;
        if l.figure != plan.figure {
            l.figure.clear();
        }
        l.lab_dropped = false;
        Ok(l)
    }

    async fn qa(&self, meta: &Meta, outline: &Outline, lessons: &[Lesson], paper: &Paper, which: &[usize]) -> Result<qa::Report> {
        let c = Course {
            meta,
            outline,
            lessons,
            figures: &paper.figures,
            model: "",
            built: "",
        };
        let lab_pages = which.iter().map(|&i| (i + 1, course::lab_page(&c, qa::ORIGIN, i))).collect();
        qa::run(qa::Input {
            course_html: course::assemble(&c, qa::ORIGIN),
            lab_pages,
            figure_prefix: Some(format!("https://arxiv.org/html/{}", meta.id)),
            chrome: &self.app.cfg.chrome,
            screenshots: true,
        })
        .await
    }

    async fn review(&self, paper_msg: &Value, outline: &Outline, lessons: &[Lesson], report: &qa::Report) -> Result<Review> {
        let mut text = String::new();
        for (i, (plan, l)) in outline.lessons.iter().zip(lessons).enumerate() {
            let qa = match report.lab(i + 1) {
                Some(r) if r.ok => "No problems found.".to_string(),
                Some(r) => r.problems.iter().map(|p| format!("- {p}")).collect::<Vec<_>>().join("\n"),
                None => "Not tested.".into(),
            };
            text.push_str(&format!(
                "## Lesson {n}: {title}\n\nPlanned key ideas: {ideas}\n\n### Prose\n{prose}\n\n### Lab: {lab}\nlab_html:\n{html}\n\nlab_js:\n{js}\n\n### Browser QA of the lab\n{qa}\n\n",
                n = i + 1,
                title = plan.title,
                ideas = plan.key_ideas.join("; "),
                prose = l.prose_html,
                lab = plan.lab.title,
                html = l.lab_html,
                js = l.lab_js,
            ));
        }
        if !report.page_problems.is_empty() {
            text.push_str(&format!("## Problems on the whole page\n{}\n\n", report.page_problems.join("\n")));
        }
        text.push_str(&format!("## Quiz\n{}\n", serde_json::to_string_pretty(&outline.quiz)?));
        let mut parts = vec![json!({"type": "text", "text": REVIEW.replace("{course}", &text)})];
        for r in &report.labs {
            if let Some(shot) = &r.screenshot_jpeg_b64 {
                parts.push(json!({"type": "text", "text": format!("Screenshot of the lab in lesson {}:", r.lesson)}));
                parts.push(json!({"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{shot}")}}));
            }
        }
        let req = Request {
            messages: self.messages(paper_msg, Value::Array(parts)),
            effort: "high",
            schema: Some(("course_review", course::review_schema())),
            affinity: &self.id,
        };
        let r: Review = self.ask(&req).await?;
        Ok(r)
    }

    /// Rewrite the quiz when something was found wrong with it. A fix that
    /// fails leaves the quiz as it was.
    async fn mend_quiz(&self, paper_msg: &Value, outline: &mut Outline, findings: &[String]) -> Result<()> {
        if findings.is_empty() {
            return Ok(());
        }
        match self.fix_quiz(paper_msg, outline, findings).await {
            Ok(q) => {
                outline.quiz = q;
                self.save("outline", &*outline).await?;
            }
            Err(e) => self.without("the quiz fix", e).await?,
        }
        Ok(())
    }

    async fn fix_quiz(&self, paper_msg: &Value, outline: &Outline, findings: &[String]) -> Result<Vec<QuizItem>> {
        #[derive(serde::Deserialize)]
        struct Quiz {
            quiz: Vec<QuizItem>,
        }
        let schema = crate::llm::strict(json!({"type": "object", "properties": {
            "quiz": course::outline_schema()["properties"]["quiz"].clone()}}));
        let task = format!(
            "# Your task: fix the quiz\n\nA reviewer found problems in this course's quiz. Return the whole quiz, corrected, with the same number of questions.\n\n<<<QUIZ\n{}\nQUIZ>>>\n\nProblems:\n{}\n",
            serde_json::to_string_pretty(&outline.quiz)?,
            findings.iter().map(|f| format!("- {f}")).collect::<Vec<_>>().join("\n")
        );
        let req = Request { messages: self.messages(paper_msg, json!(task)), effort: "medium", schema: Some(("course_quiz", schema)), affinity: &self.id };
        let q: Quiz = self.ask(&req).await?;
        let mut fixed = outline.clone();
        fixed.quiz = q.quiz;
        fixed.validate().map_err(anyhow::Error::msg)?;
        Ok(fixed.quiz)
    }

    /// What still needs fixing, by lesson index: browser QA failures, canvas
    /// text that doesn't fit at phone width, banned APIs, reviewer findings,
    /// KaTeX errors traced back to a lesson, formulas that read like a
    /// sentence, and prose that ran on past the lesson.
    fn problems(&self, lessons: &[Lesson], report: &qa::Report, review: Option<&Review>, which: &[usize]) -> BTreeMap<usize, Vec<String>> {
        let mut out: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        for &i in which {
            let mut p = banned(&lessons[i]);
            if !p.is_empty() {
                log::warn!("[{}] lesson {} lab uses banned APIs (bug or injection): {p:?}", self.id, i + 1);
            }
            if let Some(r) = report.lab(i + 1) {
                if !r.ok {
                    p.extend(r.problems.iter().cloned());
                }
                // Not a failure, so never a reason to drop the lab, but worth
                // a repair while the lesson is being written.
                p.extend(r.phone.iter().cloned());
            }
            if let Some(rv) = review.and_then(|rv| rv.lessons.iter().find(|l| l.lesson as usize == i + 1)) {
                if rv.verdict == "fix" {
                    p.extend(rv.findings.iter().map(|f| format!("reviewer: {f}")));
                }
            }
            for k in &report.page_problems {
                if let Some(snippet) = k.strip_prefix("math that KaTeX couldn't render: ") {
                    let probe: String = snippet.chars().take(24).collect();
                    if !probe.is_empty() && lessons[i].prose_html.contains(&probe) {
                        p.push(format!("this math doesn't render in KaTeX: {snippet}"));
                    }
                }
            }
            p.extend(lesson_math(report, i));
            p.extend(
                course::lesson_problems(&lessons[i])
                    .into_iter()
                    .map(|why| format!("{why}: write only this lesson, 250 to 600 words, ending with the lead into the lab")),
            );
            if !p.is_empty() {
                out.insert(i, p);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lesson(lab_dropped: bool) -> Lesson {
        Lesson { prose_html: String::new(), figure: String::new(), figure_note: String::new(), lab_html: String::new(), lab_css: String::new(), lab_js: String::new(), lab_dropped }
    }

    #[test]
    fn formulas_that_read_like_a_sentence_go_to_their_lesson_or_the_quiz() {
        let odd = |place: &str, tex: &str| qa::OddMath { place: place.into(), tex: tex.into() };
        let report = qa::Report {
            odd_math: vec![
                odd("l3", "0.80 vs 69.0% at "),
                odd("quiz 8", "1.60 beating best single model 75.2% at "),
                odd("page", "5 per month and "),
            ],
            ..Default::default()
        };
        let third = lesson_math(&report, 2);
        assert_eq!(third.len(), 1);
        assert!(third[0].contains("«0.80 vs 69.0% at »") && third[0].contains("(5 dollars)"), "{third:?}");
        assert!(lesson_math(&report, 0).is_empty());
        let quiz = quiz_math(&report);
        assert_eq!(quiz.len(), 1);
        assert!(quiz[0].starts_with("question 8: "), "{quiz:?}");
    }

    #[test]
    fn a_lab_dropped_by_an_earlier_attempt_is_not_tested_again() {
        assert_eq!(labs_to_test(&[lesson(false), lesson(true), lesson(false)]), vec![0, 2]);
        assert!(labs_to_test(&[lesson(true)]).is_empty());
    }

    #[test]
    fn a_lab_only_rewrite_keeps_the_prose_and_figure_and_takes_only_the_new_lab() {
        let old = Lesson {
            prose_html: "<p>old prose</p>".into(),
            figure: "F2".into(),
            figure_note: "Look at the left panel.".into(),
            lab_js: "draw(700)".into(),
            ..lesson(false)
        };
        let new = Lesson {
            prose_html: "<p>reworded</p>".into(),
            figure: String::new(),
            figure_note: String::new(),
            lab_html: "<canvas id=c></canvas>".into(),
            lab_js: "draw(c.clientWidth)".into(),
            ..lesson(false)
        };
        let kept = keep_prose(&old, new);
        assert_eq!((kept.prose_html.as_str(), kept.figure.as_str(), kept.figure_note.as_str()), ("<p>old prose</p>", "F2", "Look at the left panel."));
        assert_eq!((kept.lab_html.as_str(), kept.lab_js.as_str()), ("<canvas id=c></canvas>", "draw(c.clientWidth)"));
    }

    fn meta() -> Meta {
        Meta {
            id: "2610.39393".into(),
            version: 1,
            title: "A Title".into(),
            authors: vec!["A. Author".into(), "B. Author".into()],
            abstract_: String::new(),
            categories: vec![],
            license: None,
            published: None,
        }
    }

    #[test]
    fn a_text_papers_message_keeps_its_exact_text() {
        // These bytes are the cached prompt prefix of every call: changing them costs money.
        let paper = Paper { kind: "latex".into(), text: "\\section{Intro}".into(), figures: vec![], pages: vec![], pdf: None };
        assert_eq!(
            paper_message(&meta(), &paper),
            json!("<<<PAPER arXiv:2610.39393 version 1\nTitle: A Title\nAuthors: A. Author, B. Author\nSource: the LaTeX source\n\nThis paper has no figures that can be shown.\n\n\\section{Intro}\nEND PAPER>>>")
        );
    }

    #[test]
    fn a_pdf_paper_goes_in_as_every_page_image_in_order_between_the_markers() {
        let paper = Paper { kind: "pdf".into(), text: String::new(), figures: vec![], pages: vec!["QUJD".into(), "REVG".into()], pdf: None };
        let msg = paper_message(&meta(), &paper);
        let parts = msg.as_array().expect("a PDF goes in as message parts, not one string");
        // head, then a label and an image per page, then the end marker
        assert_eq!(parts.len(), 1 + 2 * 2 + 1);
        let head = parts[0]["text"].as_str().unwrap();
        assert!(head.starts_with("<<<PAPER arXiv:2610.39393 version 1\n"), "{head}");
        assert!(head.contains("all 2 pages"), "{head}");
        assert!(head.contains("This paper has no figures that can be shown."), "{head}");
        assert!(!head.contains("first 20"), "no page of the paper is withheld from the model: {head}");
        // The shape the model server was shown to read: ordinary images, as data URLs.
        assert_eq!(parts[1], json!({"type": "text", "text": "[page 1]"}));
        assert_eq!(parts[2], json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}}));
        assert_eq!(parts[3], json!({"type": "text", "text": "[page 2]"}));
        assert_eq!(parts[4], json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,REVG"}}));
        assert_eq!(parts[5], json!({"type": "text", "text": "END PAPER>>>"}));
    }

    #[test]
    fn a_stored_pdf_paper_is_held_to_the_page_limit_of_now() {
        let refusal = |e: anyhow::Error| e.downcast_ref::<Unsupported>().map(|u| u.0.clone()).expect("unsupported, so not retried");
        // Read when the limit was higher, as pictures or whole.
        let drawn = ingest::from_pages(vec!["QUJD".into(); 3]);
        assert!(refusal(check_pages(&drawn, 2).unwrap_err()).contains("more than 2 pages"));
        assert!(check_pages(&drawn, 3).is_ok());
        let whole = ingest::from_pdf(b"%PDF-1.7", 80);
        assert!(refusal(check_pages(&whole, 10).unwrap_err()).contains("more than 10 pages"));
        assert!(check_pages(&whole, 100).is_ok());
        // A text paper has no pages to count.
        let text = Paper { kind: "html".into(), text: "x".into(), figures: vec![], pages: vec![], pdf: None };
        assert!(check_pages(&text, 1).is_ok());
    }

    #[test]
    fn a_stored_pdf_paper_is_read_again_when_pdf_input_has_changed() {
        let whole = ingest::from_pdf(b"%PDF-1.7", 38);
        assert!(matches_pdf_input(&whole, PdfInput::File));
        assert!(!matches_pdf_input(&whole, PdfInput::Images), "a whole PDF would go to a server set for pictures");
        let drawn = ingest::from_pages(vec!["QUJD".into(); 3]);
        assert!(matches_pdf_input(&drawn, PdfInput::Images));
        assert!(!matches_pdf_input(&drawn, PdfInput::File));
        // A text paper is the same under either.
        let text = Paper { kind: "html".into(), text: "x".into(), figures: vec![], pages: vec![], pdf: None };
        assert!(matches_pdf_input(&text, PdfInput::Images) && matches_pdf_input(&text, PdfInput::File));
    }

    #[test]
    fn a_pdf_sent_whole_goes_in_as_one_file_between_the_markers() {
        let paper = ingest::from_pdf(b"%PDF-1.7", 38);
        let msg = paper_message(&meta(), &paper);
        let parts = msg.as_array().expect("message parts");
        assert_eq!(parts.len(), 3, "the head, the file, the end marker: {msg}");
        let head = parts[0]["text"].as_str().unwrap();
        assert!(head.starts_with("<<<PAPER arXiv:2610.39393 version 1\n"), "{head}");
        assert!(head.contains("Source: the paper's PDF, all 38 pages, attached below\n"), "{head}");
        assert!(!head.contains("[page"), "no page labels when there are no pictures: {head}");
        assert_eq!(parts[1], json!({"type": "file", "file": {"filename": "arxiv-2610-39393.pdf", "file_data": "data:application/pdf;base64,JVBERi0xLjc="}}));
        assert_eq!(parts[2], json!({"type": "text", "text": "END PAPER>>>"}));
    }

    #[test]
    fn running_out_of_credit_tells_visitors_so_and_where_to_donate() {
        // The error reaches process() wrapped in the stage's context.
        let out = anyhow::Error::from(LlmError::Budget("provider: out of credit".into())).context("outline");
        assert!(out_of_credit(&out));
        let shown = visitor_message(&out);
        assert!(shown.contains("run out of model credit"), "{shown}");
        assert!(shown.contains("https://aero-sg.us.to"), "{shown}");
        // The provider's own words stay in the log.
        assert!(!shown.contains("provider: out of credit"), "{shown}");
    }

    #[test]
    fn only_the_credit_hold_has_its_own_stage_and_the_others_keep_theirs() {
        // The page's headline keys on "credit" (frontend/src/PaperPage.tsx).
        assert_eq!(failure_stage(true, true), "credit");
        assert_eq!(failure_stage(true, false), "retrying");
        assert_eq!(failure_stage(false, false), "failed");
    }

    #[tokio::test]
    async fn a_source_that_takes_too_long_or_crashes_is_a_paper_we_cannot_read() {
        let unsupported = |e: anyhow::Error| e.downcast_ref::<Unsupported>().map(|u| u.0.clone()).expect("unsupported, so not retried");
        // Slower than its limit: given up on, and the caller is not kept waiting for it.
        let started = std::time::Instant::now();
        let slow = read_off_thread(Duration::from_millis(30), || {
            std::thread::sleep(Duration::from_millis(600));
            Ok(1)
        })
        .await;
        assert_eq!(unsupported(slow.unwrap_err()), "this paper's source took too long to read");
        assert!(started.elapsed() < Duration::from_millis(400), "{:?}", started.elapsed());
        // A crash in it is told the same way, and doesn't take the caller down.
        let crashed = read_off_thread(Duration::from_secs(5), || -> Result<u8> { panic!("a bug in a parser") }).await;
        assert_eq!(unsupported(crashed.unwrap_err()), "paper-bro couldn't read this paper's source");
        // In time: its answer, or its own error, comes through as it is.
        assert_eq!(read_off_thread(Duration::from_secs(5), || Ok(7)).await.unwrap(), 7);
        let refused = read_off_thread(Duration::from_secs(5), || -> Result<u8> { Err(Unsupported("too many pages".into()).into()) }).await;
        assert_eq!(unsupported(refused.unwrap_err()), "too many pages");
    }

    #[tokio::test]
    async fn an_answer_that_is_cut_off_is_asked_for_once_more_and_no_more() {
        use std::cell::Cell;
        let cut = || anyhow::Error::from(LlmError::Cut(Usage::default())).context("review");
        // Cut off, then fine: the second answer is the one.
        let asked = Cell::new(0);
        let answer = again_if_cut(|| {
            asked.set(asked.get() + 1);
            let n = asked.get();
            async move { if n == 1 { Err(cut()) } else { Ok("reviewed") } }
        })
        .await;
        assert_eq!((answer.unwrap(), asked.get()), ("reviewed", 2));
        // Cut off twice: given up on, after exactly two asks.
        let asked = Cell::new(0);
        let answer: Result<()> = again_if_cut(|| {
            asked.set(asked.get() + 1);
            async move { Err(cut()) }
        })
        .await;
        assert!(cut_off(&answer.unwrap_err()));
        assert_eq!(asked.get(), 2);
        // Any other failure is not asked about again, and neither is an answer.
        let asked = Cell::new(0);
        let answer: Result<()> = again_if_cut(|| {
            asked.set(asked.get() + 1);
            async move { Err(anyhow::Error::from(LlmError::Rejected("HTTP 400".into()))) }
        })
        .await;
        assert!(answer.is_err());
        assert_eq!(asked.get(), 1);
        let asked = Cell::new(0);
        let answer = again_if_cut(|| {
            asked.set(asked.get() + 1);
            async move { Ok(7) }
        })
        .await;
        assert_eq!((answer.unwrap(), asked.get()), (7, 1));
    }

    #[test]
    fn a_course_is_started_three_times_and_not_a_fourth() {
        // A claim counts the start before the build runs, so the first is 1.
        assert!(!started_too_often(1));
        assert!(!started_too_often(MAX_ATTEMPTS));
        assert!(started_too_often(MAX_ATTEMPTS + 1));
        // A visitor may try a generic failure again; this one they may not.
        assert_ne!(STARTED_TOO_OFTEN, GENERIC_FAILURE);
    }

    #[test]
    fn running_out_of_credit_in_a_call_the_build_can_skip_still_holds_the_course() {
        // The review and the quiz fix may fail without failing the build, but a 402
        // would otherwise let a course through unreviewed, with no credit message.
        // Found through every layer of context a caller may have added.
        let credit = anyhow::Error::from(LlmError::Budget("out of credit".into())).context("lesson 3").context("repair");
        assert!(survive("the review", credit).is_err());
        // Anything else is survived, and the note says what the course went without and why.
        let refused = anyhow::Error::from(LlmError::Rejected("HTTP 400: no".into()));
        assert_eq!(
            survive("the review", refused).unwrap(),
            "the review failed, and the course went on without it: model API rejected the request: HTTP 400: no"
        );
        assert!(survive("the quiz fix", anyhow::anyhow!("the model returned invalid JSON")).unwrap().starts_with("the quiz fix failed"));
    }

    #[test]
    fn other_failures_keep_their_old_messages() {
        let rejected = anyhow::Error::from(LlmError::Rejected("HTTP 400: model deactivated".into()));
        assert!(!out_of_credit(&rejected));
        assert_eq!(visitor_message(&rejected), "paper-bro hit a problem building this course.");
        let unsupported = anyhow::Error::from(Unsupported("the paper's source has too many files".into()));
        assert_eq!(visitor_message(&unsupported), "the paper's source has too many files");
    }
}
