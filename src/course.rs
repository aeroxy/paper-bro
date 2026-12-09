//! The course: what the model plans and writes, and how paper-bro assembles
//! it into one self-contained page.
//!
//! The split matters for safety. A course is served from its host's own
//! origin, next to whatever else that host runs, and the model wrote it from
//! untrusted paper text. So the page's only scripts
//! are the shell's own (shell/runtime.js); model prose goes through ammonia;
//! model text in the hero, quiz and glossary is escaped or set as
//! textContent; and every lab runs in a sandboxed iframe with an opaque
//! origin. The CSP <meta> is a second layer, not the boundary.

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::LazyLock;

use crate::arxiv::{self, Meta};
use crate::ingest::Figure;

pub const KATEX: &str = "https://cdn.jsdelivr.net/npm/katex@0.16.47/dist";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Outline {
    pub course_title: String,
    pub tagline: String,
    pub lede: String,
    pub minutes: u32,
    pub chips: Vec<String>,
    pub lessons: Vec<LessonPlan>,
    pub quiz: Vec<QuizItem>,
    pub glossary: Vec<Term>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LessonPlan {
    pub title: String,
    pub nav_title: String,
    pub eyebrow: String,
    pub minutes: u32,
    pub objectives: Vec<String>,
    pub paper_sections: Vec<String>,
    pub key_ideas: Vec<String>,
    pub figure: String,
    pub lab: LabPlan,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LabPlan {
    pub title: String,
    pub idea: String,
    pub controls: String,
    pub what_it_shows: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuizItem {
    pub question: String,
    pub options: Vec<String>,
    pub answer: u32,
    pub explanation: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Term {
    pub term: String,
    pub definition: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Lesson {
    pub prose_html: String,
    pub figure: String,
    pub figure_note: String,
    pub lab_html: String,
    pub lab_css: String,
    pub lab_js: String,
    /// Set when QA gave up on the lab: the lesson ships without it.
    #[serde(default)]
    pub lab_dropped: bool,
}

pub fn outline_schema() -> Value {
    let s = |d: &str| json!({"type": "string", "description": d});
    let strings = |d: &str| json!({"type": "array", "items": {"type": "string"}, "description": d});
    crate::llm::strict(json!({
        "type": "object",
        "properties": {
            "course_title": s("Short course name, 2 to 5 words, e.g. 'Attention, Explained'. Not the paper's title; no colon or dash."),
            "tagline": s("The big hero headline, 4-9 words, may contain one line break as \\n."),
            "lede": s("2-3 sentences: why this paper matters and what the reader will build in their head."),
            "minutes": {"type": "integer", "description": "Total minutes for the whole course."},
            "chips": strings("3-5 short facts for hero chips, each starting with an emoji."),
            "lessons": {"type": "array", "description": "6 to 10 lessons, in teaching order.", "items": {
                "type": "object",
                "properties": {
                    "title": s("Lesson headline, ending with a full stop."),
                    "nav_title": s("2-5 word version for the sidebar."),
                    "eyebrow": s("2-3 word label, e.g. 'The big idea'."),
                    "minutes": {"type": "integer"},
                    "objectives": strings("What the reader can do or explain afterwards."),
                    "paper_sections": strings("Which parts of the paper this lesson draws on."),
                    "key_ideas": strings("The specific ideas, numbers and claims from the paper to teach."),
                    "figure": s("Key of a paper figure to show in this lesson (e.g. 'F1'), or ''."),
                    "lab": {"type": "object", "properties": {
                        "title": s("Lab title."),
                        "idea": s("What the reader plays with, concretely."),
                        "controls": s("The sliders, buttons or selects and what each changes."),
                        "what_it_shows": s("The insight the reader should get from playing."),
                    }},
                },
            }},
            "quiz": {"type": "array", "description": "8 questions over the whole course.", "items": {
                "type": "object",
                "properties": {
                    "question": s("The question."),
                    "options": strings("Exactly 4 options."),
                    "answer": {"type": "integer", "description": "Index (0-3) of the correct option."},
                    "explanation": s("One or two sentences: why the answer is right."),
                },
            }},
            "glossary": {"type": "array", "description": "8-16 terms the course uses.", "items": {
                "type": "object",
                "properties": {"term": s("Term."), "definition": s("Plain-words definition.")},
            }},
        },
    }))
}

pub fn lesson_schema() -> Value {
    let s = |d: &str| json!({"type": "string", "description": d});
    crate::llm::strict(json!({
        "type": "object",
        "properties": {
            "prose_html": s("The lesson's explanation as an HTML fragment (see the contract)."),
            "figure": s("The figure key planned for this lesson, or '' for none."),
            "figure_note": s("If figure is set: one sentence telling the reader what to look at in it. Otherwise ''."),
            "lab_html": s("The lab's markup (see the contract). Never empty."),
            "lab_css": s("Extra CSS for the lab only, or ''."),
            "lab_js": s("The lab's script (see the contract)."),
        },
    }))
}

pub fn review_schema() -> Value {
    crate::llm::strict(json!({
        "type": "object",
        "properties": {
            "lessons": {"type": "array", "items": {"type": "object", "properties": {
                "lesson": {"type": "integer", "description": "Lesson number, from 1."},
                "verdict": {"type": "string", "enum": ["pass", "fix"]},
                "findings": {"type": "array", "items": {"type": "string"},
                    "description": "Specific problems to fix. Empty when the verdict is pass."},
            }}},
            "quiz_findings": {"type": "array", "items": {"type": "string"},
                "description": "Quiz questions that are wrong or ambiguous, with the fix. Empty if none."},
        },
    }))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Review {
    pub lessons: Vec<LessonReview>,
    pub quiz_findings: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LessonReview {
    pub lesson: u32,
    pub verdict: String,
    pub findings: Vec<String>,
}

impl Outline {
    /// Reject an outline the shell can't render well.
    pub fn validate(&self) -> Result<(), String> {
        let n = self.lessons.len();
        if !(4..=12).contains(&n) {
            return Err(format!("{n} lessons; plan 6 to 10"));
        }
        for (i, q) in self.quiz.iter().enumerate() {
            if q.options.len() != 4 {
                return Err(format!("quiz question {} has {} options, not 4", i + 1, q.options.len()));
            }
            if q.answer > 3 {
                return Err(format!("quiz question {} has answer index {}", i + 1, q.answer));
            }
        }
        if self.quiz.len() < 4 {
            return Err(format!("only {} quiz questions; write 8", self.quiz.len()));
        }
        Ok(())
    }
}

pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Model prose, cut down to an allowlist: no scripts, no event handlers, no
/// styles, no images (figures are placed by the assembler), https links only.
/// Any other link (`#`, a path, `//host`) loses its address and is unwrapped to
/// plain text: the page does its own navigation.
pub fn sanitize(html: &str) -> String {
    let mut b = ammonia::Builder::empty();
    b.add_tags([
        "p", "h3", "h4", "strong", "em", "b", "i", "code", "pre", "ul", "ol", "li", "blockquote", "br",
        "hr", "span", "div", "table", "thead", "tbody", "tr", "th", "td", "sup", "sub", "small", "a",
    ])
    .add_tag_attributes("a", ["href"])
    .url_schemes(["https"].into())
    .url_relative(ammonia::UrlRelative::Deny)
    .link_rel(Some("noopener noreferrer"))
    .add_allowed_classes("div", ["card", "flat", "cols", "cols3", "callout", "deeper", "formula", "emo"])
    .add_allowed_classes("span", ["mono", "num", "chip"])
    .add_allowed_classes("p", ["lede"])
    .add_allowed_classes("ol", ["steps"])
    .add_allowed_classes("ul", ["steps"]);
    BARE_LINK.replace_all(&b.clean(html).to_string(), "$1").into_owned()
}

/// An `<a>` the sanitiser left without an address.
static BARE_LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?s)<a rel="noopener noreferrer">(.*?)</a>"#).unwrap());

static CLOSE_SCRIPT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)</(script)").unwrap());
static CLOSE_STYLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)</style").unwrap());

/// JSON safe to embed in a <script type="application/json"> block.
fn embed_json(v: &Value) -> String {
    serde_json::to_string(v).unwrap().replace('<', "\\u003c")
}

pub struct Course<'a> {
    pub meta: &'a Meta,
    pub outline: &'a Outline,
    pub lessons: &'a [Lesson],
    pub figures: &'a [Figure],
    pub model: &'a str,
    pub built: &'a str,
}

fn license_name(url: &str) -> String {
    let u = url.to_ascii_lowercase();
    if u.contains("nonexclusive-distrib") {
        "arXiv non-exclusive license".into()
    } else if u.contains("publicdomain/zero") {
        "CC0".into()
    } else if let Some(rest) = u.split("creativecommons.org/licenses/").nth(1) {
        let parts: Vec<&str> = rest.trim_end_matches('/').split('/').collect();
        format!("CC {} {}", parts.first().unwrap_or(&"").to_uppercase(), parts.get(1).unwrap_or(&""))
    } else {
        url.into()
    }
}

/// `acme/tiny-model-0425` → `Tiny Model`: the model's name
/// for readers, without the provider path or a build suffix.
fn model_name(slug: &str) -> String {
    let base = slug.rsplit('/').next().unwrap_or(slug);
    let base = match base.rsplit_once('-') {
        Some((head, tail)) if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) => head,
        _ => base,
    };
    base.split('-')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut cs = w.chars();
            cs.next().map(|f| f.to_uppercase().chain(cs).collect::<String>()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn authors_line(authors: &[String]) -> String {
    match authors.len() {
        0 => "Unknown authors".into(),
        1..=4 => authors.join(", "),
        _ => format!("{}, {} and others", authors[0], authors[1]),
    }
}

/// AERO adds its own Google Analytics tag to every page it serves, right
/// after `<head>` and so before this policy. The loader starts before the
/// policy applies, but the hits it sends later don't, so GA's hosts are
/// allowed here or every course would drop out of analytics silently.
/// Courses carry no GA tag of their own.
fn csp(origin: &str) -> String {
    let (ga_script, ga_img, ga_connect) = (
        " https://*.googletagmanager.com",
        " https://*.google-analytics.com https://*.googletagmanager.com",
        " https://*.google-analytics.com https://*.analytics.google.com https://*.googletagmanager.com",
    );
    format!(
        "default-src 'none'; script-src 'unsafe-inline' https://cdn.jsdelivr.net/npm/katex@0.16.47/{ga_script}; \
         style-src 'unsafe-inline' https://cdn.jsdelivr.net/npm/; font-src https://cdn.jsdelivr.net/npm/; \
         img-src data: blob: https://arxiv.org/html/{ga_img}; \
         connect-src {origin}/paper-bro/api/lab-errors{ga_connect}; \
         frame-src 'self'; base-uri 'none'; form-action 'none'; object-src 'none'"
    )
}

const LOGO: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" style="display:none" aria-hidden="true"><symbol id="logo" viewBox="0 0 32 32"><rect width="32" height="32" rx="8" fill="#0B0B0B"/><path d="M10 8h9l4 4v12H10z" fill="none" stroke="#fff" stroke-width="1.6" stroke-linejoin="round" opacity=".85"/><path d="M13 15h7M13 18.5h7" stroke="#fff" stroke-width="1.4" stroke-linecap="round" opacity=".55"/><circle cx="22.5" cy="22.5" r="4.2" fill="#D85A30"/></symbol></svg>"##;

/// Digests (sha384) of the files the page and its labs load from the CDN,
/// which serves them exactly as published on npm. A browser refuses a file
/// that doesn't match its digest, so a file changed on the CDN is never run;
/// QA reports a page whose CDN files didn't load (qa.rs), as one would if a
/// digest here were wrong. A new version means new digests.
const KATEX_CSS_SRI: &str = "sha384-nH0MfJ44wi1dd7w6jinlyBgljjS8EJAh2JBoRad8a3VDw2K69vfaaqm4WnR+gXtA";
const KATEX_JS_SRI: &str = "sha384-CwjPRVHTvLiMBFjEoij+QZViMV5rhTOIp7CJzl24JEqpRDA1sJFHVXXLURktbYYp";
const AUTO_RENDER_SRI: &str = "sha384-bjyGPfbij8/NDKJhSGZNP/khQVgtHUE5exjm4Ydllo42FwIgYsdLO2lXGmRBf5Mz";
/// A file with a digest has to be fetched with CORS, and the CDN needn't
/// learn which course asked for it.
const CDN_ATTRS: &str = r#"crossorigin="anonymous" referrerpolicy="no-referrer""#;

/// The fonts: the packages' own stylesheets at pinned versions. Not the CDN's
/// `.min.css`, which jsDelivr minifies itself and may remake, and with which
/// it says not to use a digest.
const FONTS: &str = concat!(
    r#"<link rel="stylesheet" href="https://cdn.jsdelivr.net/npm/@fontsource/inter@5.3.0/index.css" integrity="sha384-xIqhvN2Z/Umq7Ox8y6t3uFHhjyQo0knjgs1wcj13JjTuHOGIaXBHO7eal9RhNMdd" crossorigin="anonymous" referrerpolicy="no-referrer">"#,
    r#"<link rel="stylesheet" href="https://cdn.jsdelivr.net/npm/@fontsource/inter@5.3.0/700.css" integrity="sha384-ABwFxKIeYuLxwfO9KnWKaJWmYGG07Ug5PUbvSA8+tyO6Mu3ceWIGYbq+DW5ktdGH" crossorigin="anonymous" referrerpolicy="no-referrer">"#,
    r#"<link rel="stylesheet" href="https://cdn.jsdelivr.net/npm/@fontsource/inter@5.3.0/800.css" integrity="sha384-3cPs4JJs1BZJaofPBViYLnJ19d9PukSSzhJVcd+D+o0alUa5zVFRGvZqHcwYRAgd" crossorigin="anonymous" referrerpolicy="no-referrer">"#,
    r#"<link rel="stylesheet" href="https://cdn.jsdelivr.net/npm/@fontsource/jetbrains-mono@5.3.0/index.css" integrity="sha384-+aDSenDTh79o4iTbyqV1a0t7NimPoIJzYQwPxZf88ryw9Q9RgzJimk6jI+j2DR6q" crossorigin="anonymous" referrerpolicy="no-referrer">"#,
);

/// The app's icon (frontend/index.html), inline because the page's CSP lets
/// images come only from `data:` and arXiv, and Chrome holds favicons to that.
const ICON: &str = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 32 32'%3E%3Crect width='32' height='32' rx='8' fill='%230B0B0B'/%3E%3Cpath d='M10 8h9l4 4v12H10z' fill='none' stroke='%23fff' stroke-width='1.6' stroke-linejoin='round'/%3E%3Ccircle cx='22.5' cy='22.5' r='4.2' fill='%23D85A30'/%3E%3C/svg%3E";

/// The course's lasting address: paper-bro's `/abs/<id>`, which redirects to
/// wherever the page is hosted. It is the canonical URL, the one in link
/// previews and in the sitemap (web.rs), so moving the pages again changes
/// where it redirects and not what search engines index.
pub fn course_url(origin: &str, id: &str) -> String {
    format!("{origin}/paper-bro/abs/{id}")
}

fn head(c: &Course, origin: &str, title: &str) -> String {
    let url = course_url(origin, &c.meta.id);
    let ld = embed_json(&json!({
        "@context": "https://schema.org",
        "@type": "Course",
        "name": c.outline.course_title,
        "description": c.outline.lede,
        "url": url,
        "inLanguage": "en",
        "isAccessibleForFree": true,
        "provider": {"@type": "Organization", "name": "paper-bro", "url": format!("{origin}/paper-bro/")},
        "about": {
            "@type": "ScholarlyArticle",
            "name": c.meta.title,
            "url": arxiv::abs_url(&c.meta.id),
            "author": c.meta.authors.iter().map(|a| json!({"@type": "Person", "name": a})).collect::<Vec<_>>(),
        },
    }));
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta http-equiv="Content-Security-Policy" content="{csp}">
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
{ga}
<title>{title}</title>
<meta name="description" content="{desc}">
<meta name="paper-bro" content="{id}">
<link rel="icon" href="{ICON}">
<link rel="canonical" href="{url}">
<meta property="og:type" content="article">
<meta property="og:site_name" content="paper-bro">
<meta property="og:title" content="{title}">
<meta property="og:description" content="{desc}">
<meta property="og:url" content="{url}">
<meta name="twitter:card" content="summary">
<script type="application/ld+json">{ld}</script>
{FONTS}
<link rel="stylesheet" href="{KATEX}/katex.min.css" integrity="{KATEX_CSS_SRI}" {CDN_ATTRS}>
<script defer src="{KATEX}/katex.min.js" integrity="{KATEX_JS_SRI}" {CDN_ATTRS}></script>
<script defer src="{KATEX}/contrib/auto-render.min.js" integrity="{AUTO_RENDER_SRI}" {CDN_ATTRS}></script>
<style>{css}</style>
</head>
"#,
        csp = csp(origin),
        // AERO added this tag to the courses it served; GitHub Pages serves
        // the file as it is. Browser QA blocks it, so test runs aren't counted.
        ga = crate::web::analytics_tag(crate::web::GA_ID),
        desc = esc(&c.outline.lede),
        id = esc(&c.meta.id),
        url = esc(&url),
        css = include_str!("../shell/course.css"),
    )
}

/// The data block the runtime reads: labs, quiz, and where to report errors.
fn data(c: &Course, origin: &str, only: Option<usize>) -> String {
    let mut labs = serde_json::Map::new();
    for (i, l) in c.lessons.iter().enumerate() {
        if l.lab_dropped || only.is_some_and(|o| o != i) {
            continue;
        }
        let js = CLOSE_SCRIPT.replace_all(&l.lab_js, "<\\/$1").into_owned();
        let tex = js.contains("PB.tex") || l.lab_html.contains("katex");
        labs.insert(
            format!("l{}", i + 1),
            json!({"html": l.lab_html, "css": CLOSE_STYLE.replace_all(&l.lab_css, ""), "js": js, "tex": tex}),
        );
    }
    let quiz: Vec<Value> = if only.is_some() {
        Vec::new()
    } else {
        c.outline
            .quiz
            .iter()
            .map(|q| json!({"question": q.question, "options": q.options, "answer": q.answer, "explanation": q.explanation}))
            .collect()
    };
    let mut d = json!({
        "id": c.meta.id,
        "labs": labs,
        "quiz": quiz,
        "errorUrl": format!("{origin}/paper-bro/api/lab-errors"),
        "labHead": FONTS,
        "labTex": format!(
            r#"<link rel="stylesheet" href="{KATEX}/katex.min.css" integrity="{KATEX_CSS_SRI}" {CDN_ATTRS}><script src="{KATEX}/katex.min.js" integrity="{KATEX_JS_SRI}" {CDN_ATTRS}></script>"#
        ),
        "labCss": include_str!("../shell/labkit.css"),
        "labJs": include_str!("../shell/labkit.js"),
    });
    // Only the pages browser QA loads note where canvas text lands; a
    // published page doesn't carry the recorder at all.
    if origin == crate::qa::ORIGIN {
        d["labQa"] = json!(include_str!("../shell/labqa.js"));
    }
    embed_json(&d)
}

fn scripts(c: &Course, origin: &str, only: Option<usize>) -> String {
    format!(
        "<script type=\"application/json\" id=\"pb-data\">{}</script>\n<script>{}</script>\n</body>\n</html>\n",
        data(c, origin, only),
        include_str!("../shell/runtime.js")
    )
}

fn lab_card(c: &Course, i: usize) -> String {
    let plan = &c.outline.lessons[i];
    format!(
        r#"<div class="card lab"><div class="lab-head"><div><div class="eyebrow">Lab · {n:02}</div><div class="lab-title">{title}</div></div></div><iframe class="lab-frame" data-lab="l{n}" sandbox="allow-scripts" title="{title}"></iframe></div>"#,
        n = i + 1,
        title = esc(&plan.lab.title)
    )
}

/// The figures lessons refer to that `figures` doesn't have, as
/// "lesson N: KEY". `figure()` leaves a missing one out without a word.
pub fn missing_figures(lessons: &[Lesson], figures: &[Figure]) -> Vec<String> {
    lessons
        .iter()
        .enumerate()
        .filter(|(_, l)| !l.figure.is_empty() && !figures.iter().any(|f| f.key == l.figure))
        .map(|(i, l)| format!("lesson {}: {}", i + 1, l.figure))
        .collect()
}

static FIGURE_SRC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"<figure class="paper-fig"><img src="([^"]*)""#).unwrap());

/// The image address of every figure on an assembled course page, in page order.
pub fn figure_urls(html: &str) -> Vec<String> {
    FIGURE_SRC.captures_iter(html).map(|c| c[1].to_string()).collect()
}

/// Why two pages' figures differ, if they do. Keys like `F1` count figures in
/// arXiv's rendering, so when that changes, `F1` can become a different image
/// and a lesson would show the wrong one under the same caption.
pub fn figures_changed(was: &[String], now: &[String]) -> Option<String> {
    let i = (0..was.len().max(now.len())).find(|&i| was.get(i) != now.get(i))?;
    let url = |u: Option<&String>| u.map_or("absent".to_string(), |u| u.clone());
    Some(format!("figure {} was {} and is now {}", i + 1, url(was.get(i)), url(now.get(i))))
}

fn figure(c: &Course, lesson: &Lesson) -> String {
    let Some(f) = c.figures.iter().find(|f| !lesson.figure.is_empty() && f.key == lesson.figure) else {
        return String::new();
    };
    format!(
        r#"<figure class="paper-fig"><img src="{url}" alt="{cap}" loading="lazy"><figcaption>{note} <span>{cap} From “{title}”, shown from arXiv.</span></figcaption></figure>"#,
        url = esc(&f.url),
        cap = esc(&f.caption),
        note = esc(&lesson.figure_note),
        title = esc(&c.meta.title),
    )
}

/// A course is one HTML file with everything inline, and a real one comes to
/// a few hundred KB. Past this, something went wrong building it. (AERO, which
/// hosted the pages until November 2026, took about 1 MB.)
pub const MAX_HTML: usize = 950_000;

static EMOJI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Extended_Pictographic}").unwrap());

/// A model can run off the rails partway through a field: 2605.00649's
/// tagline went on for 3,134 characters and 426 emoji, and the page showed
/// all of it as its headline. Browser QA tests the labs and the reviewer reads
/// the lessons, so the plan's display fields get their own check: far longer
/// than any real one, or more than a few emoji. And money written with `$` in
/// the plan's text that the page sets math in (see `reads_like_prose`): QA
/// finds it on the page, but no lesson or quiz fix can change the plan.
pub fn plan_problems(o: &Outline) -> Vec<String> {
    let fields = [("course title", &o.course_title, 120), ("tagline", &o.tagline, 300), ("summary", &o.lede, 900)];
    let mut problems = Vec::new();
    for (name, text, max) in fields {
        let chars = text.chars().count();
        if chars > max {
            problems.push(format!("the {name} is {chars} characters, over {max}"));
        }
        let emoji = EMOJI.find_iter(text).count();
        if emoji > 3 {
            problems.push(format!("the {name} has {emoji} emoji"));
        }
    }
    for (name, text) in shown_in_math(o) {
        for tex in DOLLARS.captures_iter(text).filter_map(|c| c.get(1)).map(|m| m.as_str()).filter(|t| reads_like_prose(t)) {
            problems.push(format!("the {name} has «{tex}» between $ signs, which the page sets as math: write amounts in words (5 dollars), never with $"));
        }
    }
    problems
}

/// The plan's text in the parts of the page that math is rendered in: the
/// hero, each lesson's heading, lab title and link, and the word bank.
fn shown_in_math(o: &Outline) -> Vec<(String, &str)> {
    let mut out = vec![("tagline".to_string(), o.tagline.as_str()), ("summary".to_string(), o.lede.as_str())];
    out.extend(o.chips.iter().map(|c| ("hero chip".to_string(), c.as_str())));
    for (i, l) in o.lessons.iter().enumerate() {
        let n = i + 1;
        out.extend([
            (format!("lesson {n} title"), l.title.as_str()),
            (format!("lesson {n} short title"), l.nav_title.as_str()),
            (format!("lesson {n} eyebrow"), l.eyebrow.as_str()),
            (format!("lesson {n} lab title"), l.lab.title.as_str()),
        ]);
    }
    for t in &o.glossary {
        out.push((format!("word bank's term «{}»", t.term), t.term.as_str()));
        out.push((format!("word bank's definition of «{}»", t.term), t.definition.as_str()));
    }
    out
}

/// Text between `$` signs, paired as the page's math rendering pairs them:
/// `$$…$$` is display math, `$…$` inline math (group 1).
static DOLLARS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\$[^$]*\$\$|\$([^$]*)\$").unwrap());

/// A lesson can run off the rails past its end too, and the reviewer let three
/// through: leaked prompt text with the quiz and its answers (2610.35959),
/// "End." over and over (2609.09345), over a hundred one-line send-offs to the
/// lab (2307.11760). They ran to 1,251 to 2,071 words, and two had 41 and 50
/// paragraphs of three words or fewer. The other 414 published lessons reach
/// 890 words, against the 250 to 600 asked for, and have at most one.
///
/// Words are counted in the parsed text, as a reader sees it: a bare `<` in
/// prose ("a < b") is text there, where stripping tags by pattern would take
/// every word up to the next `>` with it.
pub fn lesson_problems(l: &Lesson) -> Vec<String> {
    let doc = scraper::Html::parse_fragment(&l.prose_html);
    let words = |e: scraper::ElementRef| e.text().collect::<Vec<_>>().join(" ").split_whitespace().count();
    let mut problems = Vec::new();
    let n = words(doc.root_element());
    if n > MAX_LESSON_WORDS {
        problems.push(format!("the prose is {n} words, over {MAX_LESSON_WORDS}"));
    }
    let p = scraper::Selector::parse("p").unwrap();
    let tiny = doc.select(&p).filter(|e| words(*e) <= 3).count();
    if tiny > MAX_TINY_PARAGRAPHS {
        problems.push(format!("the prose has {tiny} paragraphs of three words or fewer"));
    }
    problems
}

const MAX_LESSON_WORDS: usize = 1000;
const MAX_TINY_PARAGRAPHS: usize = 5;

/// Whether a formula's TeX reads like a stretch of a sentence rather than math.
/// It is how money written with `$` shows, despite the prompt: KaTeX pairs the
/// signs, so "$0.80 vs 69.0% at $3.06" sets "0.80 vs 69.0% at " as a formula,
/// and its bare `%` starts a TeX comment that drops the rest. No KaTeX error is
/// raised. Such a formula runs from an amount, straight after its `$`, to the
/// space before the next `$`, and holds a word outside `\text{}` or is just
/// an amount and a sign ("$8.84 → $5.74" sets "8.84 → "). Real math that
/// starts with a number seldom ends in a space, so a product such as `2 ab` is
/// left alone. Checked against every formula in the 52 published courses: the
/// money spans all end in a space, and nothing else is flagged.
pub fn reads_like_prose(tex: &str) -> bool {
    if BARE_PERCENT.is_match(tex) {
        return true;
    }
    if !tex.starts_with(|c: char| c.is_ascii_digit()) || !tex.ends_with(char::is_whitespace) {
        return false;
    }
    PROSE_WORD.is_match(&MATH_WORDS.replace_all(tex, " ")) || AMOUNT_AND_SIGN.is_match(tex)
}

static BARE_PERCENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|[^\\])%").unwrap());
/// What may spell a word inside real math: `\text{…}` and its kin (one level
/// of braces inside, as in `\mathrm{cm^{-1}}`), commands, and super- and
/// subscripts (`90^{th}`).
static MATH_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\\(?:text[a-z]*|math[a-z]+|mbox|operatorname)\s*\{(?:[^{}]|\{[^{}]*\})*\}|\\[A-Za-z]+|[\^_](?:\{[^{}]*\}|[A-Za-z0-9])").unwrap()
});
/// A word of prose: two letters or more after a space. Letters stuck to a
/// number (`5DL`, `3x`) are variables.
static PROSE_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s[A-Za-z]{2,}").unwrap());
/// An amount, a sign of a character or two, and the space before the next
/// `$`: "8.84 → ". A formula that merely ends in a space (`2x + 1 `) is not it.
static AMOUNT_AND_SIGN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d[\d,.]*\s+\S{1,2}\s+$").unwrap());

/// Refuse an oversized page, with the same message wherever it is built.
pub fn check_size(html: &str) -> anyhow::Result<()> {
    if html.len() > MAX_HTML {
        anyhow::bail!("the course came out at {} KB, over the size limit", html.len() / 1024);
    }
    Ok(())
}

/// The whole course, as served from `origin`.
pub fn assemble(c: &Course, origin: &str) -> String {
    let o = c.outline;
    let id = &c.meta.id;
    let abs = arxiv::abs_url(id);
    let n = o.lessons.len();
    let mut h = head(c, origin, &format!("{} — an interactive course on arXiv:{id}", esc(&o.course_title)));
    let nav: String = o
        .lessons
        .iter()
        .enumerate()
        .map(|(i, l)| format!(r##"<a href="#l{n}"><span class="n">{n:02}</span>{t}<span class="ck" aria-hidden="true">✓</span></a>"##, n = i + 1, t = esc(&l.nav_title)))
        .chain(std::iter::once(format!(r##"<a href="#lq"><span class="n">{:02}</span>Final quiz<span class="ck" aria-hidden="true">✓</span></a>"##, n + 1)))
        .collect();
    let chips: String = o.chips.iter().map(|c| format!(r#"<span class="chip">{}</span>"#, esc(c))).collect();
    let tagline = esc(&o.tagline).replace("\\n", "<br>").replace('\n', "<br>");
    let year = c.meta.published.map(|d| d.format("%Y").to_string()).unwrap_or_default();
    h.push_str(&format!(
        r##"<body id="top">
{LOGO}
<div class="grid-bg"></div>
<header class="top"><div class="wrap">
  <a class="brand" href="{home}"><svg class="logo" aria-hidden="true"><use href="#logo"/></svg><span>{course}</span></a>
  <div class="prog"><div class="bar"><i id="progBar"></i></div><span id="progTxt">0 / {total} done</span></div>
</div></header>
<main class="wrap">
  <section class="hero">
    <div>
      <div class="eyebrow">Interactive course<span class="sep">·</span>{n} lessons<span class="sep">·</span>arXiv:{id}</div>
      <h1 class="display">{tagline}</h1>
      <p class="lede">{lede}</p>
      <div class="chips">{chips}<span class="chip live"><span class="dot"></span>~{minutes} minutes</span></div>
      <div class="cta-row"><a class="btn btn-accent" href="#l1">Start lesson 1 →</a><a class="btn btn-sec" href="#lq">Jump to the quiz</a></div>
    </div>
    <div class="inverted paper-card">
      <div class="eyebrow">The paper</div>
      <div class="t">{paper}</div>
      <div class="a">{authors}{year_sep}{year}</div>
      <p style="margin:18px 0 0;position:relative"><a href="{abs}">Read it on arXiv →</a></p>
    </div>
  </section>
  <div class="layout">
    <aside class="side"><div class="eyebrow">Lessons</div><nav id="sideNav">{nav}</nav></aside>
    <div class="content">
"##,
        home = esc(&format!("{origin}/paper-bro/")),
        course = esc(&o.course_title),
        total = n + 1,
        lede = esc(&o.lede),
        minutes = o.minutes,
        paper = esc(&c.meta.title),
        authors = esc(&authors_line(&c.meta.authors)),
        year_sep = if year.is_empty() { "" } else { " · " },
    ));
    for (i, (plan, lesson)) in o.lessons.iter().zip(c.lessons).enumerate() {
        let next = match o.lessons.get(i + 1) {
            Some(nx) => format!(r##"<a class="next" href="#l{}">Next: {} →</a>"##, i + 2, esc(&nx.nav_title)),
            None => r##"<a class="next" href="#lq">Next: the final quiz →</a>"##.to_string(),
        };
        h.push_str(&format!(
            r#"<section class="lesson" id="l{n}">
  <div class="rule"><b>{n:03}</b><span class="eyebrow">{eyebrow}</span><span class="line"></span><span class="eyebrow">~{min} min</span></div>
  <h2>{title}</h2>
{prose}
{figure}
{lab}
  <div class="lesson-foot"><button class="btn btn-sec" data-done="l{n}">✓ Mark as done</button>{next}</div>
</section>
"#,
            n = i + 1,
            eyebrow = esc(&plan.eyebrow),
            min = plan.minutes,
            title = esc(&plan.title),
            prose = sanitize(&lesson.prose_html),
            figure = figure(c, lesson),
            lab = if lesson.lab_dropped { String::new() } else { lab_card(c, i) },
        ));
    }
    let glossary: String = o
        .glossary
        .iter()
        .map(|t| format!(r#"<div class="card flat"><div class="term">{}</div><p>{}</p></div>"#, esc(&t.term), esc(&t.definition)))
        .collect();
    let license = match &c.meta.license {
        Some(url) => format!(r#" The paper’s license: <a href="{}">{}</a>."#, esc(url), esc(&license_name(url))),
        None => String::new(),
    };
    h.push_str(&format!(
        r##"<section class="lesson" id="lq">
  <div class="rule"><b>{q:03}</b><span class="eyebrow">Check yourself</span><span class="line"></span><span class="eyebrow">{nq} questions</span></div>
  <h2>Final quiz.</h2>
  <p>Pick an answer and you’ll see straight away why it’s right or wrong.</p>
  <div class="quiz" id="quiz"></div>
  <div class="inverted result" id="quizResult"><div class="mono" style="font-size:11px;letter-spacing:.14em;color:rgba(255,255,255,.6);position:relative">RESULT</div><div class="score"></div><div class="msg"></div></div>
  <div class="lesson-foot"><button class="btn btn-sec" data-done="lq">✓ Mark as done</button><a class="next" href="#top">Back to top ↑</a></div>
</section>
<section id="glossary" style="padding:44px 0;border-bottom:1px solid var(--border)">
  <div class="rule"><b>ABC</b><span class="eyebrow">Word bank</span><span class="line"></span></div>
  <h2>Word bank.</h2>
  <div class="glossary">{glossary}</div>
</section>
<section class="about" id="about" style="padding:44px 0">
  <div class="rule"><b>i</b><span class="eyebrow">About this course</span><span class="line"></span></div>
  <h2>About this course.</h2>
  <p>An AI model ({model}) wrote this course from <a href="{abs}">“{paper}”</a> by {authors} (arXiv:{id}, version {v}). It explains the paper in its own words for curious beginners, so it simplifies, and it can make mistakes. When the course and the paper disagree, the paper is right.</p>
  <p>Figures are shown straight from arXiv and belong to the paper’s authors.{license}</p>
  <p>Built on {built} by <a href="{origin}/paper-bro/">paper-bro</a>. Spotted something wrong? <a href="{origin}/paper-bro/abs/{id}?report=1">Report a problem</a>.</p>
</section>
    </div>
  </div>
</main>
<footer>Made with <a href="{origin}/paper-bro/">paper-bro</a> · turn any arXiv paper into an interactive course</footer>
"##,
        q = n + 1,
        nq = o.quiz.len(),
        model = esc(&model_name(c.model)),
        paper = esc(&c.meta.title),
        authors = esc(&authors_line(&c.meta.authors)),
        v = c.meta.version,
        built = esc(c.built),
    ));
    h.push_str(&scripts(c, origin, None));
    h
}

/// A page holding one lesson's lab alone, so QA can blame errors and hangs on
/// the right lab. Below 640 px its margins are the course page's (`.wrap`),
/// so at phone width the lab gets the width a reader's phone gives it.
pub fn lab_page(c: &Course, origin: &str, i: usize) -> String {
    let mut h = head(c, origin, "lab");
    h.push_str(&format!(
        r#"<body><style>body{{padding:24px;max-width:820px}}@media(max-width:639px){{body{{padding:24px 16px}}}}</style><div class="content">{}</div>"#,
        lab_card(c, i)
    ));
    h.push_str(&scripts(c, origin, Some(i)));
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_anything_executable() {
        let dirty = r#"<p class="lede x">Hi <b>there</b><script>alert(1)</script><img src=x onerror="fetch('/api/me')">
            <a href="javascript:alert(1)">bad</a><a href="https://arxiv.org/abs/1">ok</a>
            <div class="callout" style="position:fixed" onclick="x()">c</div><iframe src="https://evil"></iframe></p>"#;
        let clean = sanitize(dirty);
        for banned in ["<script", "onerror", "<img", "javascript:", "style=", "onclick", "<iframe", "class=\"lede x\""] {
            assert!(!clean.contains(banned), "{banned} survived: {clean}");
        }
        assert!(clean.contains(r#"<a href="https://arxiv.org/abs/1" rel="noopener noreferrer">ok</a>"#), "{clean}");
        assert!(clean.contains(r#"class="callout""#));
    }

    #[test]
    fn missing_figures_names_each_lesson_whose_figure_is_gone() {
        let lesson = |figure: &str| Lesson {
            prose_html: String::new(),
            figure: figure.into(),
            figure_note: String::new(),
            lab_html: String::new(),
            lab_css: String::new(),
            lab_js: String::new(),
            lab_dropped: false,
        };
        let figures = [Figure { key: "F1".into(), url: "https://arxiv.org/html/x/f1.png".into(), caption: String::new() }];
        let lessons = [lesson("F1"), lesson(""), lesson("F2a")];
        assert_eq!(missing_figures(&lessons, &figures), ["lesson 3: F2a"]);
        assert!(missing_figures(&lessons[..2], &figures).is_empty());
    }

    #[test]
    fn the_top_left_icon_opens_the_app_home_not_the_top_of_the_page() {
        let (meta, outline, lessons) = crate::sample::course();
        let c = Course { meta: &meta, outline: &outline, lessons: &lessons, figures: &[], model: "m", built: "today" };
        let html = assemble(&c, "https://example.test");
        assert!(html.contains(r#"<a class="brand" href="https://example.test/paper-bro/">"#), "brand link missing");
        // The quiz footer's own "Back to top" is the link that scrolls up.
        assert!(html.contains(r##"<a class="next" href="#top">Back to top ↑</a>"##));
    }

    #[test]
    fn only_the_pages_qa_loads_carry_the_canvas_text_recorder() {
        let (meta, outline, lessons) = crate::sample::course();
        let c = Course { meta: &meta, outline: &outline, lessons: &lessons, figures: &[], model: "m", built: "today" };
        let qa_data: Value = serde_json::from_str(&data(&c, crate::qa::ORIGIN, Some(0))).unwrap();
        assert_eq!(qa_data["labQa"].as_str(), Some(include_str!("../shell/labqa.js")));
        let published: Value = serde_json::from_str(&data(&c, "https://example.test", None)).unwrap();
        assert!(published.get("labQa").is_none());
        assert!(!assemble(&c, "https://example.test").contains("paper-bro QA only"));
    }

    #[test]
    fn every_file_from_the_cdn_is_pinned_and_checked_against_a_digest() {
        let (meta, outline, lessons) = crate::sample::course();
        let c = Course { meta: &meta, outline: &outline, lessons: &lessons, figures: &[], model: "m", built: "today" };
        let page = assemble(&c, "https://example.test");
        let labs: Value = serde_json::from_str(&data(&c, "https://example.test", None)).unwrap();
        let tag = Regex::new(r#"<(?:link|script)\b[^>]*"https://cdn\.jsdelivr\.net/npm/([^"]+)"[^>]*>"#).unwrap();
        let pinned = Regex::new(r"^(?:@[\w-]+/)?[\w-]+@\d+\.\d+\.\d+/").unwrap();
        for (whose, html, count) in [
            ("the page", page.as_str(), 7),
            ("a lab", labs["labHead"].as_str().unwrap(), 4),
            ("a lab with math", labs["labTex"].as_str().unwrap(), 2),
        ] {
            let tags: Vec<_> = tag.captures_iter(html).collect();
            assert_eq!(tags.len(), count, "{whose}: {html}");
            for t in tags {
                let (all, path) = (&t[0], &t[1]);
                assert!(pinned.is_match(path), "{whose}: {path} is not an exact version");
                // jsDelivr makes the .min.css of a package that doesn't ship one,
                // and may remake it: no digest would hold.
                assert!(!(path.starts_with("@fontsource/") && path.ends_with(".min.css")), "{whose}: {path} is generated by the CDN");
                assert!(all.contains(r#"integrity="sha384-"#) && all.contains(r#"crossorigin="anonymous""#), "{whose}: {all}");
            }
        }
    }

    #[test]
    fn money_written_with_dollar_signs_reads_like_prose_and_real_math_does_not() {
        // What KaTeX made of money in published courses (2610.35959, 1905.03028, 2412.20138).
        for tex in [
            "0.80 vs 69.0% at ",
            "1.60 beating best single model 75.2% at ",
            "0.56 vs ",
            "8.84 → ",
            "3.75 per task on average versus ",
            "60 on a sneaker ad. If the hidden market price that day is ",
            "1 to ",
            "2, … inform its guess at ",
            "10.” One started with ",
            "1,000. Same ",
            "120 then fell to ",
        ] {
            assert!(reads_like_prose(tex), "{tex:?} should read like prose");
        }
        // Real formulas from the same pages, and others that start with a number.
        for tex in [
            r"10^{-5}",
            r"26.62\%",
            r"\text{total cost} = \text{cost before handoff} + \text{cost after handoff}",
            r" 2x + 1 ",
            r"C_{\ell}^{EE,CMB}",
            r"RTT_{victim\leftrightarrow ARN} + T_{brute\_force}",
            "0.5",
            r"2 \times 10^{3}",
            r"1, 2, \ldots, n",
            "3x + 2",
            r"100\,\text{GB}",
            r"2\log n",
            r"6\,\mathrm{ms}",
            "z < b",
            // Real formulas from other published courses.
            r"90^{th}",
            "5DL",
            r"973\,\mathrm{cm^{-1}}",
            // Valid formulas that only end in a space.
            "2x + 1 ",
            "3 + 4 ",
            // Products, words of variables after a number but no trailing space.
            "2 ab",
            r"2 \sin xy",
        ] {
            assert!(!reads_like_prose(tex), "{tex:?} is real math");
        }
        // A bare % drops the rest of the formula, whatever it is.
        assert!(reads_like_prose("x = 50% of y"));
    }

    #[test]
    fn a_lesson_that_runs_on_or_loops_is_flagged() {
        let (_, _, lessons) = crate::sample::course();
        assert!(lessons.iter().all(|l| lesson_problems(l).is_empty()));
        let mut l = lessons[0].clone();
        l.prose_html = format!("<p>{}</p>", "word ".repeat(1001));
        assert_eq!(lesson_problems(&l), ["the prose is 1001 words, over 1000"]);
        l.prose_html = format!("<p>A paragraph about the idea itself.</p>{}", "<p>End.</p>".repeat(6));
        assert_eq!(lesson_problems(&l), ["the prose has 6 paragraphs of three words or fewer"]);
        l.prose_html = format!("<p>A paragraph about the idea itself.</p>{}", "<p>Try it.</p>".repeat(5));
        assert!(lesson_problems(&l).is_empty(), "a few short lines are fine");
        // A less-than sign, bare or encoded, is text and hides no words.
        l.prose_html = format!("<p>When a < b and c &lt; d, {}</p>", "word ".repeat(1000));
        assert_eq!(lesson_problems(&l), ["the prose is 1008 words, over 1000"]);
    }

    #[test]
    fn decoration_is_hidden_from_screen_readers() {
        let (meta, outline, lessons) = crate::sample::course();
        let c = Course { meta: &meta, outline: &outline, lessons: &lessons, figures: &[], model: "m", built: "today" };
        let html = assemble(&c, "https://example.test");
        assert!(html.contains(r#"<svg class="logo" aria-hidden="true">"#), "the brand link's logo is read out");
        // Each sidebar tick starts silent, like it starts invisible; the runtime
        // lets a done lesson's tick be read.
        let ticks = html.matches(r#"<span class="ck""#).count();
        assert_eq!(ticks, outline.lessons.len() + 1);
        assert_eq!(html.matches(r#"<span class="ck" aria-hidden="true">✓</span>"#).count(), ticks);
    }

    #[test]
    fn a_plan_with_a_runaway_display_field_is_flagged() {
        let (_, mut outline, _) = crate::sample::course();
        assert!(plan_problems(&outline).is_empty(), "{:?}", plan_problems(&outline));
        outline.tagline = format!("Geometry that keeps AI exactly on budget. {}", "🚀🤗💸".repeat(150));
        let problems = plan_problems(&outline);
        assert_eq!(problems, vec!["the tagline is 492 characters, over 300", "the tagline has 450 emoji"]);
        outline.tagline = "Geometry that keeps AI exactly on budget — no tuning, no overshoot, no waste.".into();
        outline.course_title = "x".repeat(121);
        assert_eq!(plan_problems(&outline), vec!["the course title is 121 characters, over 120"]);
    }

    #[test]
    fn a_plan_that_writes_money_with_dollar_signs_where_the_page_sets_math_is_flagged() {
        let (_, mut outline, _) = crate::sample::course();
        // A lone $ pairs with nothing, as in 2412.19437's chip and summary, and
        // real math is fine.
        outline.chips.push("💰 How to build a 671B-parameter model for $5.576M".into());
        outline.glossary[0].term = r"$\epsilon$-greedy".into();
        assert!(plan_problems(&outline).is_empty(), "{:?}", plan_problems(&outline));
        outline.lede = r"Why does a $2 model beat a $20 one, and what is $\epsilon$?".into();
        outline.lessons[1].title = "From $5 to $10 a month.".into();
        assert_eq!(
            plan_problems(&outline),
            [
                "the summary has «2 model beat a » between $ signs, which the page sets as math: write amounts in words (5 dollars), never with $",
                "the lesson 2 title has «5 to » between $ signs, which the page sets as math: write amounts in words (5 dollars), never with $",
            ]
        );
    }

    #[test]
    fn a_course_names_its_lasting_paper_bro_address_and_carries_the_icon() {
        let (meta, outline, lessons) = crate::sample::course();
        let c = Course { meta: &meta, outline: &outline, lessons: &lessons, figures: &[], model: "m", built: "today" };
        let html = assemble(&c, "https://aero.example");
        let url = "https://aero.example/paper-bro/abs/0000.00000";
        assert!(html.contains(&format!(r#"<link rel="canonical" href="{url}">"#)), "no canonical");
        assert!(html.contains(&format!(r#"<meta property="og:url" content="{url}">"#)), "no og:url");
        assert!(html.contains(&format!(r#"<link rel="icon" href="{ICON}">"#)), "no icon");
        let (csp, ga) = (html.find("Content-Security-Policy").unwrap(), html.find("googletagmanager.com/gtag/js").unwrap());
        assert!(csp < ga, "the analytics tag comes after the CSP, so the policy covers it");
        assert_eq!(html.matches(crate::web::GA_ID).count(), 2, "one gtag.js load and one config call");
        let ld = html.split(r#"<script type="application/ld+json">"#).nth(1).unwrap().split("</script>").next().unwrap();
        let ld: Value = serde_json::from_str(ld).unwrap();
        assert_eq!(ld["@type"], "Course");
        assert_eq!(ld["url"], url);
        assert_eq!(ld["about"]["url"], "https://arxiv.org/abs/0000.00000");
    }

    #[test]
    fn a_figure_that_changed_since_publication_is_reported() {
        let (meta, outline, mut lessons) = crate::sample::course();
        lessons[0].figure = "F1".into();
        let page = |url: &str| {
            let figures = [Figure { key: "F1".into(), url: url.into(), caption: "c".into() }];
            assemble(&Course { meta: &meta, outline: &outline, lessons: &lessons, figures: &figures, model: "m", built: "today" }, "https://example.test")
        };
        let (before, after) = (page("https://arxiv.org/html/x/x1.png"), page("https://arxiv.org/html/x/x2.png"));
        assert_eq!(figure_urls(&before), ["https://arxiv.org/html/x/x1.png"]);
        assert_eq!(figures_changed(&figure_urls(&before), &figure_urls(&before)), None);
        let why = figures_changed(&figure_urls(&before), &figure_urls(&after)).unwrap();
        assert!(why.contains("x1.png") && why.contains("x2.png"), "{why}");
        // A figure that vanished, or appeared, counts too.
        assert!(figures_changed(&figure_urls(&before), &[]).unwrap().contains("now absent"));
    }

    #[test]
    fn a_page_over_the_size_limit_is_refused_with_its_size() {
        assert!(check_size(&"x".repeat(MAX_HTML)).is_ok());
        let err = check_size(&"x".repeat(MAX_HTML + 1)).unwrap_err().to_string();
        assert_eq!(err, "the course came out at 927 KB, over the size limit");
    }

    #[test]
    fn sanitize_leaves_only_https_links() {
        // The page does its own navigation, and a `#` link only jumps to the top,
        // so any link without a real https address becomes plain text.
        let clean = sanitize(
            r##"<p><a href="#">Next lesson →</a> <a href="#l2">Lesson 2</a> <a href="/p/x">Back</a> <a href="//evil.example/x">cdn</a> <a>bare</a> <a href="https://arxiv.org/abs/1">the paper</a></p>"##,
        );
        assert_eq!(
            clean,
            r#"<p>Next lesson → Lesson 2 Back cdn bare <a href="https://arxiv.org/abs/1" rel="noopener noreferrer">the paper</a></p>"#
        );
    }

    #[test]
    fn embedded_json_cannot_close_its_script_tag() {
        let s = embed_json(&json!({"js": "</script><script>alert(1)</script><!--"}));
        assert!(!s.contains('<'));
        let back: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(back["js"], "</script><script>alert(1)</script><!--");
    }

    #[test]
    fn model_names_drop_the_slug() {
        assert_eq!(model_name("acme/tiny-model-0425"), "Tiny Model");
        assert_eq!(model_name("meta-models/muse-spark-open"), "Muse Spark Open");
        assert_eq!(model_name("some-model-v2"), "Some Model V2");
    }

    #[test]
    fn license_names() {
        assert_eq!(license_name("http://arxiv.org/licenses/nonexclusive-distrib/1.0/"), "arXiv non-exclusive license");
        assert_eq!(license_name("http://creativecommons.org/licenses/by/4.0/"), "CC BY 4.0");
        assert_eq!(license_name("http://creativecommons.org/publicdomain/zero/1.0/"), "CC0");
    }
}
