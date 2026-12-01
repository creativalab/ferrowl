//! HTML mail rendering with Blitz (Stylo CSS + Taffy layout + Vello CPU).
//!
//! A dedicated worker thread owns the parsed document (Blitz documents are
//! not `Send`): it renders the message into image tiles for the reader and
//! answers hit tests ("which link is under this point?") for clicks/hover.
//!
//! - Scripts never run (Blitz has no JS engine); forms do nothing.
//! - Remote resources (images, stylesheets, fonts) are fetched over
//!   http(s) only when allowed; `cid:` images come from the message parts.
//! - Long messages are split into tiles to stay below GPU texture limits.

use anyrender::render_to_buffer;
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::DocumentConfig;
use blitz_html::HtmlDocument;
use blitz_traits::net::{Bytes, NetHandler, NetProvider, Request};
use blitz_traits::shell::{ColorScheme, Viewport};
use iced::widget::image;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Tile height in physical pixels (well below the usual 8192 texture limit).
const TILE: u32 = 2048;
/// Longest message rendered, in logical pixels.
const MAX_HEIGHT: u32 = 40_000;
/// Most physical pixels painted for one message (4 bytes each, and painted
/// again on every selection change): a long, wide message on a HiDPI
/// screen is painted at a lower scale, then cut, rather than taking
/// gigabytes.
const MAX_PIXELS: u64 = 40_000_000;
const MAX_FETCHES: usize = 80;
const MAX_RESOURCE_BYTES: u64 = 8 << 20;
const FETCH_DEADLINE: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct Rendered {
    pub uid: u32,
    /// Logical width the message was asked for (and is shown at).
    pub width: u32,
    /// Shown size / painted size: below 1 when the content is wider than
    /// `width` (fixed-width newsletters) and is shrunk to fit, like mail
    /// apps do. Tile heights are in painted units.
    pub zoom: f32,
    /// Logical height of each tile, in order.
    pub tiles: Vec<(image::Handle, f32)>,
    /// Remote content was present but not loaded.
    pub blocked_remote: bool,
    /// Some text is selected (Ctrl+C copies it).
    pub selection: bool,
}

pub struct Job {
    pub uid: u32,
    pub html: String,
    pub width: u32,
    pub scale: f32,
    pub allow_remote: bool,
    /// Inline parts by Content-ID (without angle brackets).
    pub inline: HashMap<String, Vec<u8>>,
}

enum Command {
    /// Paints a message; replies `None` when a newer request replaced it.
    Render(Job, mpsc::Sender<Option<Rendered>>),
    /// Link at logical (x, y) of message `uid`.
    Hit(u32, f32, f32, mpsc::Sender<Option<String>>),
    /// Changes the text selection of message `uid` and paints it again.
    Select(u32, Select, mpsc::Sender<Option<Rendered>>),
    /// The selected text of message `uid`.
    Selected(u32, mpsc::Sender<Option<String>>),
}

/// A change to the text selection, at logical document coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Select {
    /// Mouse pressed: the selection starts (empty) here.
    Start(f32, f32),
    /// Mouse dragged: the selection now ends here.
    Extend(f32, f32),
    /// Double click: the word under the point.
    Word(f32, f32),
}

fn worker() -> &'static Mutex<mpsc::Sender<Command>> {
    static WORKER: OnceLock<Mutex<mpsc::Sender<Command>>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Command>();
        std::thread::Builder::new()
            .name("html-render".into())
            .spawn(move || run(rx))
            .expect("spawning the HTML renderer");
        Mutex::new(tx)
    })
}

fn send(cmd: Command) {
    let _ = worker().lock().unwrap_or_else(|p| p.into_inner()).send(cmd);
}

/// Why a message was not rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unrendered {
    /// A newer request came first: only that one is painted.
    Superseded,
    /// The HTML could not be painted (the renderer gave up on it).
    Failed,
}

/// Renders a message (blocking: call from a background task).
pub fn render(job: Job) -> Result<Rendered, Unrendered> {
    let (tx, rx) = mpsc::channel();
    send(Command::Render(job, tx));
    match rx.recv() {
        Ok(Some(r)) => Ok(r),
        Ok(None) => Err(Unrendered::Superseded),
        // The worker dropped the reply: it panicked on this document.
        Err(_) => Err(Unrendered::Failed),
    }
}

/// The link under a point of the last rendered message (blocking).
pub fn link_at(uid: u32, x: f32, y: f32) -> Option<String> {
    let (tx, rx) = mpsc::channel();
    send(Command::Hit(uid, x, y, tx));
    rx.recv().ok().flatten()
}

/// Applies a selection change to the last rendered message and paints
/// it again (blocking). `None` when nothing visible changed.
pub fn select(uid: u32, op: Select) -> Option<Rendered> {
    let (tx, rx) = mpsc::channel();
    send(Command::Select(uid, op, tx));
    rx.recv().ok().flatten()
}

/// The text selected in the last rendered message (blocking).
pub fn selected_text(uid: u32) -> Option<String> {
    let (tx, rx) = mpsc::channel();
    send(Command::Selected(uid, tx));
    rx.recv().ok().flatten()
}

/// A parsed message kept by the worker, so a new width only lays it out
/// and paints it again (no parsing, no downloads).
struct Loaded {
    uid: u32,
    allow_remote: bool,
    html_len: usize,
    doc: HtmlDocument,
    blocked_remote: bool,
    /// How it was last painted, to paint it again after a selection
    /// change without a new layout.
    painted: Option<Painted>,
}

#[derive(Clone, Copy)]
struct Painted {
    width: u32,
    zoom: f32,
    scale: f32,
    physical_w: u32,
    physical_h: u32,
}

fn run(rx: mpsc::Receiver<Command>) {
    let mut current: Option<Loaded> = None;
    while let Ok(cmd) = rx.recv() {
        // Blitz may panic on odd mail (e.g. a relative `url()` inside a
        // `data:` stylesheet). Keep the worker alive: drop the document;
        // the caller's reply channel closes, so it gets `None` and shows
        // the plain text instead of waiting forever.
        let step = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(&rx, &mut current, cmd)));
        if step.is_err() {
            current = None;
        }
    }
}

fn handle(rx: &mpsc::Receiver<Command>, current: &mut Option<Loaded>, cmd: Command) {
    {
        match cmd {
            Command::Render(job, reply) => {
                // Only the most recent request matters: skip stale ones.
                let mut job = job;
                let mut reply = reply;
                while let Ok(next) = rx.try_recv() {
                    match next {
                        Command::Render(j, r) => {
                            // Told apart from a failure, so the caller
                            // waits for the newer one instead of giving up.
                            let _ = reply.send(None);
                            job = j;
                            reply = r;
                        }
                        Command::Hit(_, _, _, r) => {
                            let _ = r.send(None);
                        }
                        Command::Select(_, _, r) => {
                            let _ = r.send(None);
                        }
                        Command::Selected(_, r) => {
                            let _ = r.send(None);
                        }
                    }
                }
                let same = current.as_ref().is_some_and(|c| {
                    c.uid == job.uid && c.allow_remote == job.allow_remote && c.html_len == job.html.len()
                });
                if !same {
                    *current = Some(load(&job));
                }
                let loaded = current.as_mut().expect("loaded above");
                let _ = reply.send(Some(paint(loaded, job.width, job.scale)));
            }
            Command::Hit(uid, x, y, reply) => {
                let link = match &*current {
                    Some(c) if c.uid == uid => link_in(&c.doc, x, y),
                    _ => None,
                };
                let _ = reply.send(link);
            }
            Command::Select(uid, op, reply) => {
                let rendered = match current {
                    Some(c) if c.uid == uid => {
                        if apply(&mut c.doc, op) {
                            repaint(c)
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                let _ = reply.send(rendered);
            }
            Command::Selected(uid, reply) => {
                let text = match &*current {
                    Some(c) if c.uid == uid => c.doc.get_selected_text(),
                    _ => None,
                };
                let _ = reply.send(text);
            }
        }
    }
}

/// Web addresses written as text ("…all'indirizzo: https://…") become
/// links, looking like the mail's other links: blue and underlined. An
/// address may be split across inline tags (`…teamId=</span><span>5C6…`):
/// each piece is wrapped in a link to the whole address.
fn link_bare_addresses(html: &str) -> std::borrow::Cow<'_, str> {
    // Where text is not shown or already links somewhere.
    const SKIP: [&str; 6] = ["a", "style", "script", "title", "textarea", "head"];
    // Inline tags do not break a word; any other tag does.
    const INLINE: [&str; 12] = [
        "span", "b", "i", "u", "em", "strong", "font", "small", "big", "sub", "sup", "wbr",
    ];
    let mut stream = String::new();
    // (source start, stream start, length) of each shown piece of text.
    let mut pieces: Vec<(usize, usize, usize)> = Vec::new();
    let mut skip: Vec<String> = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut i = 0;
    while i < html.len() {
        if html.as_bytes()[i] == b'<' {
            let end = if lower[i..].starts_with("<!--") {
                lower[i..].find("-->").map(|e| i + e + 3).unwrap_or(html.len())
            } else {
                tag_end(&lower, i)
            };
            // Without its `<` (and the `>`, if any, at the end).
            let tag = &lower[i + 1..end];
            let closing = tag.starts_with('/');
            let name: String = tag
                .trim_start_matches('/')
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect();
            // A trailing "/" does not close these (none is a void element):
            // `<a href=https://x.example/>` still opens a link.
            if SKIP.contains(&name.as_str()) {
                if closing {
                    if let Some(at) = skip.iter().rposition(|n| *n == name) {
                        skip.truncate(at);
                    }
                } else {
                    skip.push(name.clone());
                }
            }
            if !INLINE.contains(&name.as_str()) {
                stream.push('\n');
            }
            i = end;
            continue;
        }
        let end = html[i..].find('<').map(|e| i + e).unwrap_or(html.len());
        if skip.is_empty() {
            pieces.push((i, stream.len(), end - i));
            push_text(&mut stream, &html[i..end]);
        } else {
            stream.push('\n');
        }
        i = end;
    }
    let mut inserts: Vec<(usize, String)> = Vec::new();
    for (range, url) in crate::linkify::find(&stream) {
        let open = format!(
            r#"<a href="{}" style="color:#0b57d0;text-decoration:underline">"#,
            url.replace('"', "&quot;")
        );
        for &(src, at, len) in &pieces {
            let (from, to) = (range.start.max(at), range.end.min(at + len));
            if from < to {
                inserts.push((src + from - at, open.clone()));
                inserts.push((src + to - at, "</a>".to_string()));
            }
        }
    }
    if inserts.is_empty() {
        return std::borrow::Cow::Borrowed(html);
    }
    let mut out = String::with_capacity(html.len() + inserts.len() * 80);
    let mut last = 0;
    for (at, text) in inserts {
        out.push_str(&html[last..at]);
        out.push_str(&text);
        last = at;
    }
    out.push_str(&html[last..]);
    std::borrow::Cow::Owned(out)
}

/// Where the tag starting at `start` (a `<`) ends: just past its `>`, or
/// the end of the text. A `>` inside a quoted attribute value does not
/// end it.
fn tag_end(html: &str, start: usize) -> usize {
    let bytes = html.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'>' => return i + 1,
            b'=' => {
                i += 1;
                while bytes.get(i).is_some_and(|b| b.is_ascii_whitespace()) {
                    i += 1;
                }
                if let Some(&q @ (b'"' | b'\'')) = bytes.get(i) {
                    match html[i + 1..].find(q as char) {
                        Some(e) => i += e + 2,
                        None => return html.len(),
                    }
                }
            }
            _ => i += 1,
        }
    }
    html.len()
}

/// Adds shown text to the stream links are looked for in, at the same
/// length (offsets map back to the source). Character references become
/// spaces, so an address followed by `&nbsp;` or `&gt;` ends there; kept
/// are `&amp;` (as in `?a=1&amp;b=2`, read right again inside the link's
/// `href`) and numeric ones for characters a URL may hold.
fn push_text(stream: &mut String, text: &str) {
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        stream.push_str(&rest[..at]);
        rest = &rest[at..];
        let len = rest[1..]
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '#'))
            .filter(|&n| n > 0 && rest[1 + n..].starts_with(';'))
            .map(|n| n + 2);
        let Some(len) = len else {
            // A bare "&" (`?a=1&b=2` written without escaping).
            stream.push('&');
            rest = &rest[1..];
            continue;
        };
        let name = &rest[1..len - 1];
        let code = name
            .strip_prefix('#')
            .and_then(|n| match n.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok(),
                None => n.parse().ok(),
            });
        let url_char = code
            .and_then(char::from_u32)
            .is_some_and(|c| c.is_ascii_graphic() && !matches!(c, '<' | '>' | '"' | '\''));
        if name.eq_ignore_ascii_case("amp") || url_char {
            stream.push_str(&rest[..len]);
        } else {
            stream.extend(std::iter::repeat_n(' ', len));
        }
        rest = &rest[len..];
    }
    stream.push_str(rest);
}

/// Drops `<base>` tags that do not point to a web page: Blitz panics
/// resolving relative links against a base such as `data:` (seen in a
/// real mail).
fn without_odd_base(html: &str) -> std::borrow::Cow<'_, str> {
    let lower = html.to_ascii_lowercase();
    let mut out = String::new();
    let mut last = 0;
    let mut from = 0;
    while let Some(i) = lower[from..].find("<base").map(|i| from + i) {
        let Some(end) = lower[i..].find('>').map(|e| i + e + 1) else {
            break;
        };
        from = end;
        let tag = &lower[i..end];
        let next = tag.as_bytes().get(5).copied().unwrap_or(b'>');
        if !(next.is_ascii_whitespace() || next == b'>' || next == b'/') {
            continue;
        }
        let web = tag
            .split("href")
            .nth(1)
            .map(|v| v.trim_start_matches(|c: char| c == '=' || c == '"' || c == '\'' || c.is_whitespace()))
            .is_some_and(|v| v.starts_with("http://") || v.starts_with("https://"));
        if !web {
            out.push_str(&html[last..i]);
            last = end;
        }
    }
    if last == 0 {
        return std::borrow::Cow::Borrowed(html);
    }
    out.push_str(&html[last..]);
    std::borrow::Cow::Owned(out)
}

/// Changes the selection; false when it stayed as it was.
fn apply(doc: &mut HtmlDocument, op: Select) -> bool {
    let before = doc.get_text_selection_ranges();
    match op {
        Select::Start(x, y) => match doc.find_text_position(x, y) {
            Some((node, offset)) => doc.set_text_selection(node, offset, node, offset),
            None => doc.clear_text_selection(),
        },
        Select::Extend(x, y) => {
            doc.extend_text_selection_to_point(x, y);
        }
        Select::Word(x, y) => match doc.find_text_position(x, y) {
            Some((node, offset)) => {
                let text = doc
                    .get_node(node)
                    .and_then(|n| n.element_data())
                    .and_then(|e| e.inline_layout_data.as_ref())
                    .map(|l| l.text.clone())
                    .unwrap_or_default();
                let (start, end) = word_at(&text, offset);
                doc.set_text_selection(node, start, node, end);
            }
            None => doc.clear_text_selection(),
        },
    }
    doc.get_text_selection_ranges() != before
}

/// Byte range of the word around `offset` (letters, digits, `_`, and the
/// `.`/`@`/`-` inside addresses and codes).
fn word_at(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    let is_word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '@');
    let mut start = offset;
    for (i, c) in text[..offset].char_indices().rev() {
        if !is_word(c) {
            break;
        }
        start = i;
    }
    let mut end = offset;
    for (i, c) in text[offset..].char_indices() {
        if !is_word(c) {
            break;
        }
        end = offset + i + c.len_utf8();
    }
    // Trailing dots and dashes end sentences, not words.
    while end > start && text[..end].ends_with(['.', '-']) {
        end -= 1;
    }
    (start, end)
}

fn link_in(doc: &HtmlDocument, x: f32, y: f32) -> Option<String> {
    let hit = doc.hit(x, y)?;
    let mut node = doc.get_node(hit.node_id);
    while let Some(n) = node {
        if let Some(el) = n.element_data()
            && el.name.local == blitz_dom::local_name!("a")
            && let Some(href) = el.attr(blitz_dom::local_name!("href"))
        {
            return Some(href.trim().to_string());
        }
        node = n.parent.and_then(|p| doc.get_node(p));
    }
    None
}

/// Fetches resources on background threads; counts what is in flight.
struct Net {
    allow_remote: bool,
    inline: HashMap<String, Bytes>,
    pending: Arc<AtomicUsize>,
    started: AtomicUsize,
    blocked: Arc<AtomicUsize>,
}

impl NetProvider for Net {
    // Every request is answered, with no bytes when it is not loaded:
    // Blitz does not lay out a document while a stylesheet is pending, so
    // one left unanswered (blocked, failed, relative) left the mail blank.
    fn fetch(&self, _doc: usize, request: Request, handler: Box<dyn NetHandler>) {
        let url = request.url.to_string();
        if let Some(cid) = url.strip_prefix("cid:") {
            let cid = percent_decode(cid);
            let data = self.inline.get(cid.trim_matches(['<', '>'])).cloned();
            handler.bytes(url, data.unwrap_or_default());
            return;
        }
        let remote = (url.starts_with("https://") || url.starts_with("http://")) && !url.contains(NO_HOST);
        if !remote {
            handler.bytes(url, Bytes::new());
            return;
        }
        if !self.allow_remote {
            self.blocked.fetch_add(1, Ordering::SeqCst);
            handler.bytes(url, Bytes::new());
            return;
        }
        if self.started.fetch_add(1, Ordering::SeqCst) >= MAX_FETCHES {
            handler.bytes(url, Bytes::new());
            return;
        }
        let pending = self.pending.clone();
        pending.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            let data = fetch(&url).map(Bytes::from).unwrap_or_default();
            handler.bytes(url, data);
            pending.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

fn fetch(url: &str) -> Option<Vec<u8>> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(FETCH_DEADLINE))
        .build()
        .into();
    let mut response = agent.get(url).call().ok()?;
    response
        .body_mut()
        .with_config()
        .limit(MAX_RESOURCE_BYTES)
        .read_to_vec()
        .ok()
}

/// The base of documents: relative links in mail lead nowhere, and are
/// never fetched.
const NO_HOST: &str = "ferrowl.invalid";

/// Text the message does not style gets the app's font (Inter), as other
/// mail apps give it theirs, instead of the browser default (a serif).
/// The message's own styles still win over this.
const DEFAULT_STYLE: &str = "body { font-family: Inter, sans-serif; }";

/// Sans-serif fonts mail asks for that Linux usually lacks: shown in Inter.
const SANS_ALIASES: [&str; 14] = [
    "Helvetica Neue",
    "Helvetica",
    "Arial",
    "Verdana",
    "Tahoma",
    "Segoe UI",
    "-apple-system",
    "BlinkMacSystemFont",
    "SF Pro Text",
    "SF Pro Display",
    "Myriad Set Pro",
    "Lucida Grande",
    "Geneva",
    "Calibri",
];

/// System fonts plus the fonts bundled with the app.
fn fonts() -> parley::FontContext {
    static FONTS: OnceLock<parley::FontContext> = OnceLock::new();
    FONTS
        .get_or_init(|| {
            use parley::fontique::{Blob, FontInfoOverride, GenericFamily};
            let mut ctx = parley::FontContext::new();
            let mut inter = Vec::new();
            for font in crate::ui::FONTS {
                for (family, _) in ctx.collection.register_fonts(Blob::new(Arc::new(font)), None) {
                    if ctx.collection.family_name(family) == Some("Inter") && !inter.contains(&family) {
                        inter.push(family);
                    }
                }
            }
            // Mail asks for the fonts of Mac and Windows, missing on Linux,
            // where each fell back to a different system font. They all get
            // Inter, the app's font, as do the generic sans-serif families.
            for font in &crate::ui::FONTS[..4] {
                for name in SANS_ALIASES {
                    ctx.collection.register_fonts(
                        Blob::new(Arc::new(*font)),
                        Some(FontInfoOverride {
                            family_name: Some(name),
                            ..Default::default()
                        }),
                    );
                }
            }
            for generic in [
                GenericFamily::SansSerif,
                GenericFamily::SystemUi,
                GenericFamily::UiSansSerif,
            ] {
                let others: Vec<_> = ctx.collection.generic_families(generic).collect();
                let all = inter
                    .iter()
                    .copied()
                    .chain(others.into_iter().filter(|f| !inter.contains(f)));
                ctx.collection
                    .set_generic_families(generic, all.collect::<Vec<_>>().into_iter());
            }
            ctx
        })
        .clone()
}

/// Parses the message and waits (bounded) for its images and style sheets.
fn load(job: &Job) -> Loaded {
    let scale = job.scale.clamp(1.0, 3.0);
    let width = job.width.max(200);
    let pending = Arc::new(AtomicUsize::new(0));
    let blocked = Arc::new(AtomicUsize::new(0));
    let net = Net {
        allow_remote: job.allow_remote,
        inline: job
            .inline
            .iter()
            .map(|(k, v)| (k.clone(), Bytes::from(v.clone())))
            .collect(),
        pending: pending.clone(),
        started: AtomicUsize::new(0),
        blocked: blocked.clone(),
    };
    let physical_w = (width as f32 * scale).round() as u32;
    let config = DocumentConfig {
        viewport: Some(Viewport::new(
            physical_w,
            (800.0 * scale) as u32,
            scale,
            ColorScheme::Light,
        )),
        net_provider: Some(Arc::new(net)),
        // Blitz's default base is a `data:` URL, which cannot resolve the
        // relative links some mail has (it panics). `.invalid` never resolves.
        base_url: Some(format!("https://{NO_HOST}/")),
        font_ctx: Some(fonts()),
        ua_stylesheets: vec![
            blitz_dom::UserAgentStylesheet::default_sheet(),
            blitz_dom::UserAgentStylesheet::parse(DEFAULT_STYLE),
        ],
        ..Default::default()
    };
    // A text/html part is HTML whatever it declares: Blitz parses anything
    // starting with an XHTML doctype or `<html xmlns=…xhtml>` as XML, where
    // the HTML user-agent styles do not apply (head, title and style text
    // show up, paragraphs and tables collapse). A leading comment keeps its
    // sniffing off and is harmless to the HTML parser.
    let html = format!("<!---->{}", link_bare_addresses(&without_odd_base(&job.html)));
    let mut doc = HtmlDocument::from_html(&html, config);
    resolve(&mut doc);
    // Wait for images/stylesheets (bounded), then lay out again.
    let deadline = Instant::now() + FETCH_DEADLINE;
    while pending.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(15));
    }
    resolve(&mut doc);
    Loaded {
        uid: job.uid,
        allow_remote: job.allow_remote,
        html_len: job.html.len(),
        doc,
        blocked_remote: blocked.load(Ordering::SeqCst) > 0,
        painted: None,
    }
}

/// Lays the document out, keeping its table parts in the table.
///
/// Blitz's table layout only takes cells (and rows, row groups) as the
/// table's content: a `td` a style sheet turns into a block is dropped with
/// everything in it. Many newsletters do exactly that below ~620 px to
/// stack their columns on phones (`.stack .column { display: block }`), and
/// the reader pane is often that narrow, so their pictures and text
/// vanished. Such parts are put back into the table (columns side by side,
/// shrunk to fit like any wide mail) and the document laid out again.
fn resolve(doc: &mut HtmlDocument) {
    doc.resolve(0.0);
    // A row turned into a block hides its cells' state until it is fixed:
    // a few rounds cover nested cases; real mail needs one.
    for _ in 0..4 {
        let mut parts = detached_table_parts(doc);
        parts.extend(fixed_height_cells(doc, &parts));
        if parts.is_empty() {
            return;
        }
        let mut mutator = doc.mutate();
        for (id, style) in parts {
            let name = blitz_dom::QualName::new(None, blitz_dom::ns!(), blitz_dom::local_name!("style"));
            mutator.set_attribute(id, name, &style);
        }
        drop(mutator);
        // Laid out again from scratch: Blitz's incremental pass keeps the
        // text of a cell that was a block unpainted (the cell takes its
        // room, the words never show), which blanked whole newsletters.
        doc.set_incremental_layout(false);
        doc.resolve(0.0);
        doc.set_incremental_layout(true);
    }
}

/// Table parts (inside a table, row group or row) laid out as anything but
/// a table part or nothing, with the style attribute that brings each back.
fn detached_table_parts(doc: &HtmlDocument) -> Vec<(blitz_dom::NodeId, String)> {
    use style::values::specified::box_::{DisplayInside, DisplayOutside};
    let tree = doc.tree();
    let display = |id| {
        tree.get(id)
            .and_then(|n: &blitz_dom::Node| n.primary_styles().map(|s| s.clone_display()))
    };
    tree.iter()
        .filter_map(|(id, node)| {
            let el = node.element_data()?;
            let wanted = match el.name.local.as_ref() {
                "td" | "th" => "table-cell",
                "tr" => "table-row",
                "tbody" | "thead" | "tfoot" => "table-row-group",
                _ => return None,
            };
            let parent = display(node.parent?)?;
            if !matches!(
                parent.inside(),
                DisplayInside::Table
                    | DisplayInside::TableRowGroup
                    | DisplayInside::TableHeaderGroup
                    | DisplayInside::TableFooterGroup
                    | DisplayInside::TableRow
            ) {
                return None;
            }
            let own = display(id)?;
            if own.outside() == DisplayOutside::None
                || !matches!(
                    own.inside(),
                    DisplayInside::Flow | DisplayInside::FlowRoot | DisplayInside::Flex | DisplayInside::Grid
                )
            {
                return None;
            }
            // `!important` in the style attribute outranks the sheet's
            // rule, `!important` or not.
            let old = el.attr(blitz_dom::local_name!("style")).unwrap_or_default();
            Some((id, format!("{old};display:{wanted} !important")))
        })
        .collect()
}

/// Table cells with a length `height`, with the style attribute that makes
/// it a minimum (`skip` lists cells already getting a new style attribute,
/// which is extended instead).
///
/// In a table a cell's height is a minimum: the row grows when the content
/// needs more room. Blitz keeps the cell at that height and lets the rest
/// spill over the next row, so a price line that wraps in a narrow pane
/// (`<td height="26">`) was painted over the text below it.
fn fixed_height_cells(
    doc: &HtmlDocument,
    skip: &[(blitz_dom::NodeId, String)],
) -> Vec<(blitz_dom::NodeId, String)> {
    use style::values::computed::Size;
    let mut out = Vec::new();
    for (id, node) in doc.tree().iter() {
        let Some(el) = node.element_data() else { continue };
        if !matches!(el.name.local.as_ref(), "td" | "th") {
            continue;
        }
        let Some(styles) = node.primary_styles() else {
            continue;
        };
        let Size::LengthPercentage(lp) = styles.clone_height() else {
            continue;
        };
        let Some(px) = lp.0.to_length().map(|l| l.px()) else {
            continue;
        };
        if px <= 0.0 {
            continue;
        }
        let fix = format!("height:auto !important;min-height:{px}px !important");
        match skip.iter().position(|(s, _)| *s == id) {
            // Set after the detached part's style, so this one (which
            // includes it) is the one kept.
            Some(i) => out.push((id, format!("{};{fix}", skip[i].1))),
            None => {
                let old = el.attr(blitz_dom::local_name!("style")).unwrap_or_default();
                out.push((id, format!("{old};{fix}")));
            }
        }
    }
    out
}

/// Lays the loaded message out at `width` and paints it into tiles.
fn paint(loaded: &mut Loaded, width: u32, scale: f32) -> Rendered {
    let scale = scale.clamp(1.0, 3.0);
    let width = width.max(200);
    let doc = &mut loaded.doc;
    let layout = |doc: &mut HtmlDocument, w: u32| {
        let physical_w = (w as f32 * scale).round() as u32;
        doc.set_viewport(Viewport::new(
            physical_w,
            (800.0 * scale) as u32,
            scale,
            ColorScheme::Light,
        ));
        doc.set_viewport_scroll(blitz_dom::Point { x: 0.0, y: 0.0 });
        resolve(doc);
        physical_w
    };
    let mut physical_w = layout(doc, width);
    // Content wider than the room (a 600 px table): lay it out at its own
    // width and show it shrunk, instead of cutting its right side.
    let content_w = (doc.root_element().scrollable_overflow().x1 / scale as f64).ceil() as u32;
    let mut zoom = 1.0;
    if content_w > width + 1 {
        let laid = content_w.min(width * 3);
        physical_w = layout(doc, laid);
        zoom = width as f32 / laid as f32;
    }

    // The content's height, not the root box's: with `html, body
    // { height: 100% }` the root is as tall as the viewport and the rest
    // overflows it.
    let root = doc.root_element();
    let content = (root.scrollable_overflow().y1 / scale as f64) as f32;
    let height = (root.final_layout().size.height.max(content).ceil() as u32).clamp(1, MAX_HEIGHT);
    let mut scale = scale;
    let mut physical_h = (height as f32 * scale).ceil() as u32;
    // Over the pixel budget: a lower scale (not below 1), laid out again.
    if physical_w as u64 * physical_h as u64 > MAX_PIXELS && scale > 1.0 {
        let laid_w = physical_w as f32 / scale;
        let fit = (MAX_PIXELS as f32 / (laid_w * height as f32)).sqrt();
        scale = fit.clamp(1.0, scale);
        physical_w = (laid_w * scale).round() as u32;
        doc.set_viewport(Viewport::new(
            physical_w,
            (800.0 * scale) as u32,
            scale,
            ColorScheme::Light,
        ));
        doc.set_viewport_scroll(blitz_dom::Point { x: 0.0, y: 0.0 });
        resolve(doc);
        physical_h = (height as f32 * scale).ceil() as u32;
    }
    // Still over (very long and wide even at scale 1): the end is cut.
    physical_h = physical_h.min((MAX_PIXELS / physical_w.max(1) as u64).max(1) as u32);
    let painted = Painted {
        width,
        zoom,
        scale,
        physical_w,
        physical_h,
    };
    loaded.painted = Some(painted);
    tiles(loaded, painted)
}

/// Paints the message as last laid out again (after a selection change).
fn repaint(loaded: &mut Loaded) -> Option<Rendered> {
    let painted = loaded.painted?;
    Some(tiles(loaded, painted))
}

/// Paints the laid-out message into tiles.
fn tiles(loaded: &mut Loaded, painted: Painted) -> Rendered {
    let Painted {
        width,
        zoom,
        scale,
        physical_w,
        physical_h,
    } = painted;
    let doc = &mut loaded.doc;
    // Paint tile by tile: a viewport as tall as the tile, scrolled to it.
    let mut tiles = Vec::new();
    let mut y = 0;
    while y < physical_h {
        let h = TILE.min(physical_h - y);
        doc.set_viewport(Viewport::new(physical_w, h, scale, ColorScheme::Light));
        resolve(doc);
        doc.set_viewport_scroll(blitz_dom::Point {
            x: 0.0,
            y: y as f64 / scale as f64,
        });
        let pixels = render_to_buffer::<VelloCpuImageRenderer, _>(
            |scene| blitz_paint::paint_scene(scene, doc, scale as f64, physical_w, h, 0, 0),
            physical_w,
            h,
        );
        tiles.push((image::Handle::from_rgba(physical_w, h, pixels), h as f32 / scale));
        y += h;
    }
    // Full-height, unscrolled viewport so hit testing works anywhere.
    doc.set_viewport(Viewport::new(physical_w, physical_h, scale, ColorScheme::Light));
    resolve(doc);
    doc.set_viewport_scroll(blitz_dom::Point { x: 0.0, y: 0.0 });

    Rendered {
        uid: loaded.uid,
        width,
        zoom,
        tiles,
        blocked_remote: loaded.blocked_remote,
        selection: doc.has_text_selection(),
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(h), Some(l)) = (
                bytes.get(i + 1).and_then(|b| (*b as char).to_digit(16)),
                bytes.get(i + 2).and_then(|b| (*b as char).to_digit(16)),
            )
        {
            out.push((h * 16 + l) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The renderer keeps only the latest request: tests take turns.
    static SERIAL: Mutex<()> = Mutex::new(());

    #[test]
    fn renders_tiles_and_finds_links() {
        let _turn = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let html = r#"<html><body style="margin:0">
            <div style="height:3000px;background:#eee">
              <a href="https://ferrowl.com/x" style="display:block;height:100px">link</a>
            </div>
            <img src="cid:logo@x" width="10" height="10">
            <img src="https://tracker.invalid/p.gif">
        </body></html>"#;
        let mut inline = HashMap::new();
        inline.insert("logo@x".to_string(), vec![0u8; 4]);
        let r = render(Job {
            uid: 7,
            html: html.into(),
            width: 600,
            scale: 1.0,
            allow_remote: false,
            inline,
        })
        .unwrap();
        assert_eq!(r.width, 600);
        assert!(r.tiles.len() >= 2, "3000px+ must be split into tiles");
        let total: f32 = r.tiles.iter().map(|(_, h)| h).sum();
        assert!(total >= 3000.0);
        assert!(r.blocked_remote, "remote image must be blocked");
        assert_eq!(link_at(7, 50.0, 50.0).as_deref(), Some("https://ferrowl.com/x"));
        assert_eq!(link_at(7, 50.0, 2000.0), None);
        assert_eq!(link_at(8, 50.0, 50.0), None, "other message");
    }

    #[test]
    fn bare_addresses_become_styled_links() {
        let got = link_bare_addresses(
            r#"<style>a{x:url(https://no.example)}</style><p>Vai su https://a.example/x?id=</span><span>42</span>. Già <a href="https://b.example">https://b.example</a></p>"#,
        );
        let open = r#"<a href="https://a.example/x?id=42" style="color:#0b57d0;text-decoration:underline">"#;
        assert_eq!(
            got,
            format!(
                r#"<style>a{{x:url(https://no.example)}}</style><p>Vai su {open}https://a.example/x?id=</a></span><span>{open}42</a></span>. Già <a href="https://b.example">https://b.example</a></p>"#
            )
        );
        assert!(matches!(
            link_bare_addresses("<p>niente</p>"),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn unclosed_tag_at_the_end_does_not_panic() {
        for html in ["a <", "<", "https://a.example <", "<a href=\"x", "<!--"] {
            let _ = link_bare_addresses(html);
        }
        let open = r#"<a href="https://a.example" style="color:#0b57d0;text-decoration:underline">"#;
        assert_eq!(
            link_bare_addresses("vedi https://a.example <"),
            format!("vedi {open}https://a.example</a> <")
        );
    }

    #[test]
    fn addresses_end_at_character_references() {
        let open = |u: &str| format!(r#"<a href="{u}" style="color:#0b57d0;text-decoration:underline">"#);
        let a = open("https://a.example");
        for (html, want) in [
            (
                "https://a.example&nbsp;to",
                format!("{a}https://a.example</a>&nbsp;to"),
            ),
            (
                "https://a.example&#160;to",
                format!("{a}https://a.example</a>&#160;to"),
            ),
            (
                "&lt;https://a.example&gt;",
                format!("&lt;{a}https://a.example</a>&gt;"),
            ),
        ] {
            assert_eq!(link_bare_addresses(html), want);
        }
        // `&amp;` belongs to the address; in the href it reads as "&".
        let q = open("https://a.example/?a=1&amp;b=2");
        assert_eq!(
            link_bare_addresses("https://a.example/?a=1&amp;b=2 ok"),
            format!("{q}https://a.example/?a=1&amp;b=2</a> ok")
        );
    }

    #[test]
    fn links_with_odd_tags_are_left_alone() {
        // Unquoted href ending in "/": still an open link, not self-closed.
        let html = "<a href=https://a.example/>https://a.example/</a>";
        assert_eq!(link_bare_addresses(html), html);
        // A ">" inside a quoted attribute does not end the tag.
        let html = r#"<a title="1 > 0" href="https://a.example">https://a.example</a>"#;
        assert_eq!(link_bare_addresses(html), html);
        let html = r#"<p title='x>https://no.example'>testo</p>"#;
        assert_eq!(link_bare_addresses(html), html);
    }

    #[test]
    fn plain_text_addresses_are_links() {
        let _turn = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        // As in an Apple Support mail: the address split across spans.
        let html = r#"<html><body style="margin:0;font:16px sans-serif;width:2000px">
            <p style="margin:0"><span>Carichi qui: https://developer.apple.com/contact/file-upload/?teamId=</span><span>5C6VYPSHRS</span><span>.</span></p>
        </body></html>"#;
        render(Job {
            uid: 24,
            html: html.into(),
            width: 600,
            scale: 1.0,
            allow_remote: false,
            inline: HashMap::new(),
        })
        .unwrap();
        let url = "https://developer.apple.com/contact/file-upload/?teamId=5C6VYPSHRS";
        let hits: Vec<_> = (0..120)
            .filter_map(|i| link_at(24, i as f32 * 5.0, 8.0))
            .collect();
        assert!(hits.iter().any(|l| l == url), "{hits:?}");
        assert!(
            hits.iter().all(|l| l == url),
            "only the address is a link: {hits:?}"
        );
        assert!(hits.len() < 120, "the words before it are not");
    }

    #[test]
    fn survives_a_relative_url_in_a_data_stylesheet() {
        let _turn = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let job = |uid: u32, html: &str| Job {
            uid,
            html: html.into(),
            width: 600,
            scale: 1.0,
            allow_remote: true,
            inline: HashMap::new(),
        };
        // Seen in a real mail: blitz panics resolving a relative URL
        // against a `data:` base.
        assert!(
            without_odd_base(r#"<BASE href="data:x,">a<base href="https://a.b/">"#)
                == r#"a<base href="https://a.b/">"#
        );
        let first = render(job(
            21,
            r#"<html><head><base href="data:text/css;charset=utf-8;base64,">
            <link rel="stylesheet" href="/wss/fonts/?family=Myriad+Set+Pro&v=2"></head>
            <body>Hi</body></html>"#,
        ));
        assert!(first.is_ok(), "the odd <base> is dropped, so it renders");
        // Whatever happened to that one, the next message still renders.
        assert!(render(job(22, "<html><body>Next</body></html>")).is_ok());
    }

    #[test]
    fn unloaded_stylesheets_do_not_blank_the_mail() {
        let _turn = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let html = r#"<html><head>
            <link rel="stylesheet" href="/wss/fonts/?family=Myriad+Set+Pro&v=2">
            <link rel="stylesheet" href="https://example.invalid/style.css"></head>
            <body><p style="height:300px">Come inviare i file</p></body></html>"#;
        let r = render(Job {
            uid: 23,
            html: html.into(),
            width: 600,
            scale: 1.0,
            allow_remote: false,
            inline: HashMap::new(),
        })
        .unwrap();
        let height: f32 = r.tiles.iter().map(|(_, h)| h).sum();
        assert!(height >= 300.0, "laid out despite the stylesheets: {height}");
    }

    #[test]
    fn drag_and_double_click_select_text() {
        let _turn = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let html = r#"<html><body style="margin:0;font:16px sans-serif">
            <p style="margin:0">Your order code is ABC-123.</p>
            <p style="margin:0">Second line here</p>
            <div style="height:5000px"></div>
        </body></html>"#;
        let r = render(Job {
            uid: 9,
            html: html.into(),
            width: 600,
            scale: 2.0,
            allow_remote: false,
            inline: HashMap::new(),
        })
        .unwrap();
        assert!(!r.selection);
        assert!(
            select(9, Select::Start(1.0, 8.0)).is_none(),
            "an empty selection paints nothing"
        );
        let started = Instant::now();
        let r = select(9, Select::Extend(590.0, 28.0)).expect("drag repaints");
        eprintln!("repaint of {} tiles: {:?}", r.tiles.len(), started.elapsed());
        assert!(r.selection);
        let text = selected_text(9).unwrap();
        assert!(text.starts_with("Your order code is ABC-123."), "{text:?}");
        assert!(text.contains("Second line"), "{text:?}");
        assert!(select(10, Select::Start(1.0, 8.0)).is_none(), "other message");
        // Double click on the code takes it whole.
        let x = (0..600).map(|x| x as f32).find(|&x| {
            select(9, Select::Word(x, 8.0));
            selected_text(9).as_deref() == Some("ABC-123")
        });
        assert!(x.is_some(), "double click selects ABC-123");
    }

    #[test]
    fn words_stop_at_spaces_and_sentence_ends() {
        let t = "Code: ABC-123. Mail fabio@ferrowl.com now";
        let at = |w: &str| {
            let i = t.find(w).unwrap() + 1;
            let (a, b) = word_at(t, i);
            &t[a..b]
        };
        assert_eq!(at("ABC"), "ABC-123");
        assert_eq!(at("fabio"), "fabio@ferrowl.com");
        assert_eq!(at("now"), "now");
        assert_eq!(word_at(t, t.len()), (t.len() - 3, t.len()));
    }

    #[test]
    fn xhtml_doctype_is_parsed_as_html() {
        let _turn = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        for head in [
            "<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Transitional//EN\"\n\"http://www.w3.org/TR/xhtml1/DTD/xhtml1-transitional.dtd\">\n<html>",
            "<html xmlns=\"http://www.w3.org/1999/xhtml\">",
        ] {
            let html = format!(
                "{head}<head><title>T</title><style>div {{ height: 500px }}</style></head>\
                 <body style=\"margin:0\"><div>a</div></body></html>"
            );
            let r = render(Job {
                uid: 9,
                html,
                width: 600,
                scale: 1.0,
                allow_remote: false,
                inline: HashMap::new(),
            })
            .unwrap();
            let total: f32 = r.tiles.iter().map(|(_, h)| h).sum();
            assert!((500.0..520.0).contains(&total), "style must apply, got {total}");
        }
    }

    #[test]
    fn full_height_body_keeps_its_overflow() {
        let _turn = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let html = r#"<html style="height:100%"><body style="height:100%;margin:0">
            <div style="height:2000px">top</div><p>footer</p></body></html>"#;
        let job = |width| Job {
            uid: 11,
            html: html.into(),
            width,
            scale: 1.0,
            allow_remote: false,
            inline: HashMap::new(),
        };
        let total = |r: Rendered| r.tiles.iter().map(|(_, h)| h).sum::<f32>();
        assert!(
            total(render(job(600)).unwrap()) > 2000.0,
            "footer cut at the viewport"
        );
        // Same message, new width: laid out again from the kept document.
        let r = render(job(400)).unwrap();
        assert_eq!(r.width, 400);
        assert!(total(r) > 2000.0);
    }

    #[test]
    fn cell_height_is_a_minimum() {
        let _turn = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        // A price cell of a listing newsletter: `height="26"` and a line
        // that wraps in a narrow pane. The row grows; nothing spills over
        // the next one.
        let html = r#"<body style="margin:0"><table cellpadding="0" cellspacing="0">
            <tr><td height="20" valign="bottom"><div style="height:300px">price</div></td></tr>
            <tr><td style="height:10px"><div style="height:200px">details</div></td></tr>
            </table></body>"#;
        let r = render(Job {
            uid: 14,
            html: html.into(),
            width: 600,
            scale: 1.0,
            allow_remote: false,
            inline: HashMap::new(),
        })
        .unwrap();
        let total: f32 = r.tiles.iter().map(|(_, h)| h).sum();
        assert!(total >= 500.0, "rows kept at the cells' heights: {total}");
    }

    #[test]
    fn cells_turned_into_blocks_stay_in_the_table() {
        let _turn = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        // The phone layout of many newsletters: cells become blocks (here
        // even with `!important`), cells meant for phones only stay hidden.
        let html = r#"<style>.stack { display: block !important }</style>
            <table width="600"><tr>
            <td class="stack"><div style="height:300px">picture</div></td>
            <td style="display:none"><div style="height:900px">hidden</div></td>
            </tr></table>"#;
        let r = render(Job {
            uid: 12,
            html: html.into(),
            width: 600,
            scale: 1.0,
            allow_remote: false,
            inline: HashMap::new(),
        })
        .unwrap();
        let height: f32 = r.tiles.iter().map(|(_, h)| h).sum();
        assert!((300.0..900.0).contains(&height), "height {height}");
    }

    #[test]
    fn text_of_cells_turned_into_blocks_is_painted() {
        let _turn = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        // A shipping notice (Qapla/BEE template) showed nothing at all: its
        // cells took their room but their words were never painted.
        let html = r#"<style>.stack .column { width: 100%; display: block }</style>
            <table class="stack" width="500"><tbody><tr>
            <td class="column"><h1>Your order has shipped</h1></td>
            </tr></tbody></table>"#;
        let r = render(Job {
            uid: 13,
            html: html.into(),
            width: 500,
            scale: 1.0,
            allow_remote: false,
            inline: HashMap::new(),
        })
        .unwrap();
        let dark = r
            .tiles
            .iter()
            .map(|(handle, _)| match handle {
                iced::advanced::image::Handle::Rgba { pixels, .. } => {
                    pixels.chunks(4).filter(|p| p[3] > 0 && p[0] < 128).count()
                }
                _ => 0,
            })
            .sum::<usize>();
        assert!(dark > 100, "no text painted ({dark} dark pixels)");
    }

    /// Renders `$FERROWL_HTML` and writes its tiles next to it (manual check).
    #[test]
    #[ignore = "manual: needs FERROWL_HTML"]
    fn dump_tiles() {
        let _turn = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let path = std::path::PathBuf::from(std::env::var("FERROWL_HTML").unwrap());
        let html = std::fs::read_to_string(&path).unwrap();
        let t = Instant::now();
        let job = |width| Job {
            uid: 1,
            html: html.clone(),
            width,
            scale: 1.0,
            allow_remote: true,
            inline: HashMap::new(),
        };
        render(job(500)).unwrap();
        println!("first render {:?}", t.elapsed());
        let t = Instant::now();
        render(job(600)).unwrap();
        println!("re-render at a new width {:?}", t.elapsed());
        let r = render(Job {
            uid: 1,
            html,
            width: 700,
            scale: 1.0,
            allow_remote: true,
            inline: HashMap::new(),
        })
        .unwrap();
        for (i, (handle, h)) in r.tiles.iter().enumerate() {
            let iced::advanced::image::Handle::Rgba {
                width,
                height,
                pixels,
                ..
            } = handle
            else {
                panic!()
            };
            let f = std::fs::File::create(path.with_extension(format!("tile{i}.png"))).unwrap();
            let mut e = png::Encoder::new(f, *width, *height);
            e.set_color(png::ColorType::Rgba);
            e.write_header().unwrap().write_image_data(pixels).unwrap();
            println!("tile {i}: {width}x{height} logical h {h}");
        }
    }
}
