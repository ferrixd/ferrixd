//! Link previews (`[link_previews]`): the server reads the page a channel
//! message links to and sends its title, description and picture as a
//! `TAGMSG` with the `obsidianirc/link-preview-*` tags, so that no reader's
//! client has to ask the site.
//!
//! The pages and pictures are somebody else's data:
//! - Every request, redirects included, goes to `https` on port 443 of a host
//!   with public addresses only ([`crate::netclient::fetch_public`]).
//! - Size, time, redirects, parallel requests and requests per user are
//!   limited, and a link is read once per `cache_minutes`.
//! - A picture is decoded and written anew as a small JPEG, in a process of
//!   its own ([`shrink_picture`]): a crash there costs one picture.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use parking_lot::{Mutex, RwLock};
use tokio::sync::{OnceCell, OwnedSemaphorePermit, Semaphore};

use crate::config::LinkPreviewConfig;
use crate::netclient::{self, Limits, OffLimits, Response, Url};

/// The page's title; in every preview.
pub const TITLE_TAG: &str = "obsidianirc/link-preview-title";
/// The page's description.
pub const SNIPPET_TAG: &str = "obsidianirc/link-preview-snippet";
/// The URL of the picture, on this server.
pub const PICTURE_TAG: &str = "obsidianirc/link-preview-meta";

/// The longest title or description, in bytes.
const MAX_TEXT: usize = 500;
/// The longest link that is read.
const MAX_URL: usize = 2048;
/// How much of a page is read: what a preview needs stands at its start.
const MAX_PAGE: usize = 1024 * 1024;
/// The largest picture that is loaded.
const MAX_PICTURE: usize = 5 * 1024 * 1024;
/// The largest picture that is stored.
const MAX_STORED: u64 = 512 * 1024;
/// The longest side of a stored picture, and the shortest of a useful one.
const PICTURE_SIDE: u32 = 640;
const PICTURE_MIN_SIDE: u32 = 32;
const MAX_REDIRECTS: usize = 3;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
/// For a whole preview, waiting included.
const TOTAL_TIMEOUT: Duration = Duration::from_secs(25);
const PICTURE_TIMEOUT: Duration = Duration::from_secs(10);
/// Previews made at once, and previews waiting or being made.
const WORKERS: usize = 4;
const QUEUE: usize = 64;
const MAX_CACHED: usize = 1000;
/// Named neither after the version nor after this server.
const USER_AGENT: &str = "Mozilla/5.0 (compatible; ferrixd-link-preview)";

/// What a page says about itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Page {
    /// Its title.
    pub title: Option<String>,
    /// Its description.
    pub description: Option<String>,
    /// The picture it names, as written there.
    pub picture: Option<String>,
}

/// A finished preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    title: String,
    snippet: Option<String>,
    /// The file name of the picture.
    picture: Option<String>,
}

/// Gets one URL, without following redirects: URL, `Accept`, and the most
/// bytes of the body to read, the rest being left out.
pub type Fetcher = Arc<
    dyn Fn(
            String,
            &'static str,
            usize,
        ) -> Pin<Box<dyn Future<Output = std::io::Result<Response>> + Send>>
        + Send
        + Sync,
>;

fn public_fetcher(off_limits: Arc<RwLock<Arc<OffLimits>>>) -> Fetcher {
    Arc::new(move |url, accept, max_body| {
        let off_limits = off_limits.read().clone();
        Box::pin(async move {
            let limits = Limits {
                timeout: REQUEST_TIMEOUT,
                max_body,
            };
            let headers = [("Accept", accept), ("User-Agent", USER_AGENT)];
            netclient::fetch_public(&url, &headers, limits, &off_limits).await
        })
    })
}

/// The program that shrinks pictures. It is this one, so its file has to be the
/// one that was there when we started.
#[derive(Debug)]
struct Program {
    path: PathBuf,
    /// What the file was like; `None` if the path leads to the running program
    /// whatever happens to the file.
    seen: Option<std::io::Result<FileMark>>,
}

/// What changes when a file is replaced or written to.
#[derive(Debug, PartialEq, Eq)]
struct FileMark {
    size: u64,
    written: SystemTime,
    /// Device, inode, and time of the last change of either.
    #[cfg(unix)]
    unix: (u64, u64, i64, i64),
}

impl FileMark {
    fn of(path: &Path) -> std::io::Result<Self> {
        let refused = |what: &str| {
            let kind = std::io::ErrorKind::PermissionDenied;
            Err(std::io::Error::new(kind, what.to_owned()))
        };
        if !path.is_absolute() {
            return refused("the path of the program is not known");
        }
        let meta = std::fs::metadata(path)?;
        if !meta.is_file() {
            return refused("the program is not a file");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.mode() & 0o002 != 0 {
                return refused("everybody can write to the program");
            }
        }
        Ok(Self {
            size: meta.len(),
            written: meta.modified()?,
            #[cfg(unix)]
            unix: {
                use std::os::unix::fs::MetadataExt;
                (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
            },
        })
    }
}

impl Program {
    fn this() -> Self {
        // The kernel's link to what is running, not to what has its name now.
        let linked = Path::new("/proc/self/exe");
        if linked.exists() {
            return Self {
                path: linked.to_owned(),
                seen: None,
            };
        }
        Self::at(std::env::current_exe().unwrap_or_default())
    }

    fn at(path: PathBuf) -> Self {
        let seen = Some(FileMark::of(&path));
        Self { path, seen }
    }

    /// The path, if the program is still the same.
    fn checked(&self) -> std::io::Result<&Path> {
        if let Some(seen) = &self.seen {
            let now = FileMark::of(&self.path)?;
            if !seen.as_ref().is_ok_and(|seen| *seen == now) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "the program was replaced; pictures need a restart",
                ));
            }
        }
        Ok(&self.path)
    }
}

/// The previews of links already read: when, and what came of it.
type Cache = HashMap<String, (Instant, Arc<OnceCell<Option<Preview>>>)>;

/// State of the link previews.
pub struct Previews {
    config: RwLock<LinkPreviewConfig>,
    /// The address of the `[web]` listener, where the pictures are.
    base_url: RwLock<Option<String>>,
    cache: Mutex<Cache>,
    /// Previews each user asked for in the minute that began then.
    asked: Mutex<HashMap<String, (Instant, u32)>>,
    queue: Arc<Semaphore>,
    workers: Semaphore,
    fetcher: RwLock<Fetcher>,
    /// What is never asked.
    off_limits: Arc<RwLock<Arc<OffLimits>>>,
    /// The program that shrinks pictures: this one.
    program: RwLock<Program>,
}

impl std::fmt::Debug for Previews {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Previews")
            .field("config", &*self.config.read())
            .finish_non_exhaustive()
    }
}

impl Default for Previews {
    fn default() -> Self {
        let off_limits: Arc<RwLock<Arc<OffLimits>>> = Arc::default();
        Self {
            config: RwLock::default(),
            base_url: RwLock::default(),
            cache: Mutex::default(),
            asked: Mutex::default(),
            queue: Arc::new(Semaphore::new(QUEUE)),
            workers: Semaphore::new(WORKERS),
            fetcher: RwLock::new(public_fetcher(off_limits.clone())),
            off_limits,
            program: RwLock::new(Program::this()),
        }
    }
}

impl Previews {
    /// Replace the configuration (start and `REHASH`). `names` are those of
    /// this server, next to the one in `base_url`.
    pub fn set_config(
        &self,
        config: LinkPreviewConfig,
        base_url: Option<String>,
        mut names: Vec<String>,
    ) {
        names.extend(base_url.as_deref().and_then(host_of));
        *self.off_limits.write() = Arc::new(OffLimits::new(&names, &config.blocked_hosts));
        if *self.config.read() != config {
            self.cache.lock().clear();
        }
        *self.config.write() = config;
        *self.base_url.write() = base_url;
    }

    /// Whether previews are made here.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.config.read().enabled
    }

    /// Get pages from `fetcher` instead of the network, and shrink pictures
    /// with `program` (tests).
    pub fn replace_backends(&self, fetcher: Fetcher, program: PathBuf) {
        *self.fetcher.write() = fetcher;
        *self.program.write() = Program::at(program);
    }

    /// The link in `text` a preview is to be made of, if there is one and
    /// `user` has not asked for too many. The permit is the place in the
    /// queue.
    #[must_use]
    pub fn admit(&self, user: &str, text: &str) -> Option<(String, OwnedSemaphorePermit)> {
        let per_minute = {
            let config = self.config.read();
            if !config.enabled {
                return None;
            }
            config.per_minute
        };
        let link = first_link(text)?;
        // Our own files: an encrypted one has no title, and its key must not
        // turn up in a request.
        let own = self.base_url.read().as_deref().and_then(host_of);
        if own.is_some() && own == host_of(&link) {
            return None;
        }
        // The place first: without one, nothing is made, and nothing counts.
        let place = self.queue.clone().try_acquire_owned().ok()?;
        {
            let now = Instant::now();
            let mut asked = self.asked.lock();
            asked.retain(|_, (since, _)| now.duration_since(*since) < Duration::from_secs(60));
            let (_, count) = asked.entry(user.to_owned()).or_insert((now, 0));
            if *count >= per_minute {
                return None;
            }
            *count += 1;
        }
        Some((link, place))
    }

    /// The preview of `link`: a new one, or the one made before.
    pub async fn preview(&self, link: &str) -> Option<Preview> {
        let cell = {
            let now = Instant::now();
            let keep = Duration::from_secs(self.config.read().cache_minutes.saturating_mul(60));
            let mut cache = self.cache.lock();
            cache.retain(|_, (since, _)| now.duration_since(*since) < keep);
            if cache.len() >= MAX_CACHED
                && !cache.contains_key(link)
                && let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, (since, _))| *since)
                    .map(|(link, _)| link.clone())
            {
                cache.remove(&oldest);
            }
            let entry = cache.entry(link.to_owned());
            entry.or_insert_with(|| (now, Arc::default())).1.clone()
        };
        // Whoever comes second waits for the first. A page that takes too
        // long is not asked again either.
        let mut preview = cell
            .get_or_init(|| async {
                tokio::time::timeout(TOTAL_TIMEOUT, self.make(link))
                    .await
                    .unwrap_or_default()
            })
            .await
            .clone()?;
        // Pictures are deleted when there are too many.
        if let Some(name) = &preview.picture
            && !self.picture_path(name).is_some_and(|path| path.exists())
        {
            preview.picture = None;
        }
        Some(preview)
    }

    async fn make(&self, link: &str) -> Option<Preview> {
        let _worker = self.workers.acquire().await.ok()?;
        let accept = "text/html,application/xhtml+xml";
        let (url, page) = self.get(link, accept, MAX_PAGE).await?;
        let kind = page.header("content-type")?.to_ascii_lowercase();
        if !(kind.starts_with("text/html") || kind.starts_with("application/xhtml+xml")) {
            return None;
        }
        let page = read_page(&decode(&page.body, &kind)?);
        let title = page.title?;
        let picture = match page.picture.and_then(|picture| join(&url, &picture)) {
            Some(picture) => self.store_picture(&picture).await,
            None => None,
        };
        Some(Preview {
            title,
            snippet: page.description,
            picture,
        })
    }

    /// Get `link`, following redirects, each of them checked like the first.
    async fn get(
        &self,
        link: &str,
        accept: &'static str,
        max_body: usize,
    ) -> Option<(String, Response)> {
        let fetcher = self.fetcher.read().clone();
        let mut url = link.to_owned();
        for _ in 0..=MAX_REDIRECTS {
            let response = fetcher(url.clone(), accept, max_body)
                .await
                // (Without the address: what people link to is not logged.)
                .inspect_err(|err| tracing::debug!(kind = ?err.kind(), "link preview: no answer"))
                .ok()?;
            match response.status {
                200 => return Some((url, response)),
                301 | 302 | 303 | 307 | 308 => url = join(&url, response.header("location")?)?,
                _ => return None,
            }
        }
        None
    }

    fn picture_path(&self, name: &str) -> Option<PathBuf> {
        let directory = self.config.read().image_dir.clone()?;
        valid_picture_name(name).then(|| directory.join(name))
    }

    /// The stored picture `name`.
    pub async fn picture(&self, name: &str) -> Option<Vec<u8>> {
        tokio::fs::read(self.picture_path(name)?).await.ok()
    }

    /// Load the picture at `link` and store a small copy. Returns its name.
    async fn store_picture(&self, link: &str) -> Option<String> {
        self.config.read().image_dir.as_ref()?;
        self.base_url.read().as_ref()?;
        let accept = "image/jpeg,image/png,image/webp";
        let (_, picture) = self.get(link, accept, MAX_PICTURE).await?;
        // (One cut short is as long as the limit.)
        if picture.body.len() >= MAX_PICTURE {
            return None;
        }
        let small = self.shrink(picture.body).await?;
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).ok()?;
        let name: String = id.iter().map(|b| format!("{b:02x}")).collect::<String>() + ".jpg";
        let path = self.picture_path(&name)?;
        let write = async {
            if let Some(directory) = path.parent() {
                tokio::fs::create_dir_all(directory).await?;
            }
            tokio::fs::write(&path, small).await
        };
        if let Err(err) = write.await {
            tracing::warn!(%err, "link preview: storing a picture failed");
            return None;
        }
        self.tidy().await;
        Some(name)
    }

    /// Run [`shrink_picture`] in a process of its own.
    async fn shrink(&self, picture: Vec<u8>) -> Option<Vec<u8>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let program = self.program.read().checked().map(Path::to_owned);
        let program = program
            .inspect_err(|err| tracing::warn!(%err, "link preview: cannot check pictures"))
            .ok()?;
        let mut child = tokio::process::Command::new(program)
            .arg(SHRINK_COMMAND)
            .env_clear()
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .inspect_err(|err| tracing::warn!(%err, "link preview: cannot check pictures"))
            .ok()?;
        let mut input = child.stdin.take()?;
        let output = child.stdout.take()?;
        let work = async {
            let mut small = Vec::new();
            let feed = async move {
                // (A program that ends early closes its input.)
                let _ = input.write_all(&picture).await;
                drop(input);
            };
            let mut limited = output.take(MAX_STORED + 1);
            let ((), read) = tokio::join!(feed, limited.read_to_end(&mut small));
            read.ok()?;
            let good = child.wait().await.ok()?.success();
            (good && !small.is_empty() && small.len() as u64 <= MAX_STORED).then_some(small)
        };
        tokio::time::timeout(PICTURE_TIMEOUT, work).await.ok()?
    }

    /// Delete the pictures that are too old, and the oldest beyond the quota.
    pub async fn tidy(&self) {
        let (directory, days, quota) = {
            let config = self.config.read();
            let Some(directory) = config.image_dir.clone() else {
                return;
            };
            (directory, config.image_days, config.image_quota_bytes)
        };
        let work = move || tidy_directory(&directory, days, quota, SystemTime::now());
        let _ = tokio::task::spawn_blocking(work).await;
    }

    /// The tags of the `TAGMSG` with `preview` of a link in message `msgid`.
    #[must_use]
    pub fn tags(&self, preview: &Preview, msgid: &str) -> String {
        let escape = ferrix_protocol::tags::escape_value;
        let mut tags = format!("+reply={msgid};{TITLE_TAG}={}", escape(&preview.title));
        if let Some(snippet) = &preview.snippet {
            tags.push_str(&format!(";{SNIPPET_TAG}={}", escape(snippet)));
        }
        if let (Some(name), Some(base)) = (&preview.picture, &*self.base_url.read()) {
            let url = format!("{base}/previews/{name}");
            tags.push_str(&format!(";{PICTURE_TAG}={}", escape(&url)));
        }
        tags
    }
}

/// Delete old pictures every hour, forever.
pub fn spawn_tidying(server: Arc<crate::state::Server>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(3600));
        loop {
            tick.tick().await;
            server.previews.tidy().await;
        }
    });
}

fn tidy_directory(directory: &Path, days: u64, quota: u64, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    // Only files of ours: somebody may have named a directory with others.
    let mut pictures: Vec<(SystemTime, u64, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_str().is_some_and(valid_picture_name))
        .filter_map(|entry| {
            let meta = entry.metadata().ok().filter(std::fs::Metadata::is_file)?;
            Some((meta.modified().ok()?, meta.len(), entry.path()))
        })
        .collect();
    pictures.sort_by_key(|picture| std::cmp::Reverse(picture.0));
    let keep = Duration::from_secs(days.saturating_mul(86_400));
    let mut total: u64 = 0;
    for (written, size, path) in pictures {
        total = total.saturating_add(size);
        let old = days > 0 && now.duration_since(written).is_ok_and(|age| age > keep);
        if (old || total > quota)
            && let Err(err) = std::fs::remove_file(&path)
        {
            tracing::warn!(%err, "link preview: deleting a picture failed");
        }
    }
}

fn valid_picture_name(name: &str) -> bool {
    name.strip_suffix(".jpg").is_some_and(|id| {
        id.len() == 32
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn is_preview_tag(tag: &str) -> bool {
    let key = tag.split('=').next().unwrap_or(tag);
    [TITLE_TAG, SNIPPET_TAG, PICTURE_TAG].contains(&key)
}

/// Whether `tags` hold a link preview.
#[must_use]
pub fn is_preview(tags: &str) -> bool {
    tags.split(';').any(is_preview_tag)
}

/// `tags` without a link preview: only a server makes one.
#[must_use]
pub fn without_preview(tags: &str) -> String {
    let kept: Vec<&str> = tags.split(';').filter(|tag| !is_preview_tag(tag)).collect();
    kept.join(";")
}

// ----------------------------------------------------------------- links ---

fn host_of(url: &str) -> Option<String> {
    Url::parse(url).ok().map(|u| u.host.to_ascii_lowercase())
}

/// The first link in a message, ready to be requested: `https` only, without
/// its fragment. None in a CTCP other than `ACTION`.
#[must_use]
pub fn first_link(text: &str) -> Option<String> {
    if text.starts_with('\x01') && !text.starts_with("\x01ACTION ") {
        return None;
    }
    // (Control characters are formatting.)
    text.split(|c: char| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | '"' | '`'))
        .find_map(|word| {
            let start = word.to_ascii_lowercase().find("https://")?;
            // (What ends the sentence can stand before a fragment, too.)
            let link = word.get(start..)?.split('#').next()?;
            requestable(trim_link(link))
        })
}

/// `link` without the punctuation of the sentence around it.
fn trim_link(mut link: &str) -> &str {
    let count = |c| link.matches(c).count();
    // Closing brackets that were never opened are the sentence's, too.
    let mut round = count(')').saturating_sub(count('('));
    let mut square = count(']').saturating_sub(count('['));
    while let Some(last) = link.chars().next_back() {
        match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' | '_' | '|' => {}
            ')' if round > 0 => round -= 1,
            ']' if square > 0 => square -= 1,
            _ => break,
        }
        link = &link[..link.len() - last.len_utf8()];
    }
    link
}

/// `url` as it is requested: https on its usual port, letters beyond ASCII
/// encoded, no fragment.
fn requestable(url: &str) -> Option<String> {
    let url = url.split('#').next()?;
    let rest = url
        .get(..8)
        .filter(|scheme| scheme.eq_ignore_ascii_case("https://"))
        .and_then(|_| url.get(8..))?;
    let mut out = String::from("https://");
    for c in rest.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    let parsed = Url::parse(&out).ok()?;
    // (A name in other letters would have to be translated first.)
    let named = !parsed.host.is_empty() && !parsed.host.contains('%');
    (out.len() <= MAX_URL && parsed.port == 443 && named).then_some(out)
}

/// The address `target` (of a redirect or a picture) names on page `base`.
fn join(base: &str, target: &str) -> Option<String> {
    let target = target.trim();
    let scheme_end = target.find(':');
    let absolute = scheme_end.is_some_and(|colon| !target[..colon].contains(['/', '?', '#']));
    if absolute {
        return requestable(target);
    }
    if let Some(rest) = target.strip_prefix("//") {
        return requestable(&format!("https://{rest}"));
    }
    let base = Url::parse(base).ok()?;
    let path = base.path.split(['?', '#']).next().unwrap_or("/");
    let path = if target.starts_with('/') {
        target.to_owned()
    } else if target.is_empty() || target.starts_with(['?', '#']) {
        format!("{path}{target}")
    } else {
        let directory = path.rfind('/').map_or("/", |slash| &path[..=slash]);
        format!("{directory}{target}")
    };
    requestable(&format!("https://{}{path}", base.host_header()))
}

// ------------------------------------------------------------------ page ---

/// The text of a page: UTF-8, or Latin-1 as the only other encoding.
fn decode(body: &[u8], content_type: &str) -> Option<String> {
    match std::str::from_utf8(body) {
        Ok(text) => return Some(text.to_owned()),
        // The end of what was read can split a character.
        Err(err) if err.error_len().is_none() => {
            return Some(String::from_utf8_lossy(&body[..err.valid_up_to()]).into_owned());
        }
        Err(_) => {}
    }
    let start = String::from_utf8_lossy(&body[..body.len().min(2048)]).to_ascii_lowercase();
    let latin = ["iso-8859-1", "windows-1252"]
        .iter()
        .any(|name| content_type.contains(name) || start.contains(name));
    latin.then(|| body.iter().map(|&b| char::from(b)).collect())
}

/// Read title, description and picture from the `<title>` and `<meta>`
/// elements of an HTML page. What is written for previews comes first.
#[must_use]
pub fn read_page(html: &str) -> Page {
    let mut found: HashMap<&'static str, String> = HashMap::new();
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        rest = &rest[open + 1..];
        if let Some(comment) = rest.strip_prefix("!--") {
            let Some(end) = comment.find("-->") else {
                break;
            };
            rest = &comment[end + 3..];
            continue;
        }
        let name_len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric())
            .count();
        let name = rest[..name_len].to_ascii_lowercase();
        rest = &rest[name_len..];
        match name.as_str() {
            "meta" => {
                let (attributes, after) = read_attributes(rest);
                rest = after;
                let get = |key: &str| {
                    let mut all = attributes.iter();
                    all.find(|(name, _)| name == key)
                        .map(|(_, value)| value.as_str())
                };
                let (Some(key), Some(content)) =
                    (get("property").or_else(|| get("name")), get("content"))
                else {
                    continue;
                };
                let key = key.trim().to_ascii_lowercase();
                if let Some(known) = META.iter().find(|known| **known == key)
                    && !content.trim().is_empty()
                {
                    found.entry(known).or_insert_with(|| unescape(content));
                }
            }
            "title" | "script" | "style" | "svg" | "noscript" | "template" => {
                let (_, after) = read_attributes(rest);
                let end = find_end(after, &name);
                if name == "title" {
                    let text = unescape(&after[..end]);
                    found.entry("title").or_insert(text);
                }
                rest = &after[end..];
            }
            _ => {}
        }
    }
    let mut first = |keys: &[&'static str]| keys.iter().find_map(|key| found.remove(key));
    let text = |raw: Option<String>| raw.map(|raw| tidy_text(&raw)).filter(|s| !s.is_empty());
    Page {
        title: text(first(&["og:title", "twitter:title", "title"])),
        description: text(first(&[
            "og:description",
            "twitter:description",
            "description",
        ])),
        picture: first(&["og:image:secure_url", "og:image", "twitter:image"])
            .map(|url| url.trim().to_owned())
            .filter(|url| url.len() <= MAX_URL),
    }
}

/// The `<meta>` names that are read.
const META: [&str; 8] = [
    "og:title",
    "twitter:title",
    "og:description",
    "twitter:description",
    "description",
    "og:image:secure_url",
    "og:image",
    "twitter:image",
];

/// Where the end tag of element `name` begins in `html`, or its end.
fn find_end(html: &str, name: &str) -> usize {
    let mut from = 0;
    while let Some(at) = html[from..].find("</") {
        let start = from + at;
        let after = &html.as_bytes()[start + 2..];
        if after.len() >= name.len() && after[..name.len()].eq_ignore_ascii_case(name.as_bytes()) {
            return start;
        }
        from = start + 2;
    }
    html.len()
}

/// The attributes of the tag whose name has just been read (names in lower
/// case), and what comes after the tag.
fn read_attributes(tag: &str) -> (Vec<(String, String)>, &str) {
    const MAX_ATTRIBUTES: usize = 32;
    let mut attributes = Vec::new();
    let mut rest = tag;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
        if let Some(after) = rest.strip_prefix('>') {
            return (attributes, after);
        }
        if rest.is_empty() {
            return (attributes, rest);
        }
        // (A name may begin with `=`.)
        let name_end = rest
            .char_indices()
            .find(|&(i, c)| {
                c.is_ascii_whitespace() || matches!(c, '/' | '>') || (c == '=' && i > 0)
            })
            .map_or(rest.len(), |(i, _)| i);
        let name = rest[..name_end].to_ascii_lowercase();
        rest = rest[name_end..].trim_start_matches(|c: char| c.is_ascii_whitespace());
        let mut value = "";
        if let Some(after) = rest.strip_prefix('=') {
            let after = after.trim_start_matches(|c: char| c.is_ascii_whitespace());
            let quote = after.chars().next().filter(|c| matches!(c, '"' | '\''));
            if let Some(quote) = quote {
                let inner = &after[1..];
                let end = inner.find(quote).unwrap_or(inner.len());
                value = &inner[..end];
                rest = inner.get(end + 1..).unwrap_or("");
            } else {
                let end = after
                    .find(|c: char| c.is_ascii_whitespace() || c == '>')
                    .unwrap_or(after.len());
                value = &after[..end];
                rest = &after[end..];
            }
        }
        if attributes.len() < MAX_ATTRIBUTES {
            attributes.push((name, value.to_owned()));
        }
    }
}

/// Replace character references (`&amp;`, `&#8211;`, …).
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let reference = rest
            .bytes()
            .take(10)
            .position(|b| b == b';')
            .and_then(|end| Some((character(&rest[..end])?, end)));
        match reference {
            Some((c, end)) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => out.push('&'),
        }
    }
    out.push_str(rest);
    out
}

fn character(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let code = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16),
            None => number.parse(),
        };
        return char::from_u32(code.ok()?);
    }
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "ndash" => '–',
        "mdash" => '—',
        "hellip" => '…',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "laquo" => '«',
        "raquo" => '»',
        "middot" => '·',
        "bull" => '•',
        "copy" => '©',
        "auml" => 'ä',
        "ouml" => 'ö',
        "uuml" => 'ü',
        "Auml" => 'Ä',
        "Ouml" => 'Ö',
        "Uuml" => 'Ü',
        "szlig" => 'ß',
        "eacute" => 'é',
        "egrave" => 'è',
        "agrave" => 'à',
        "ccedil" => 'ç',
        "ntilde" => 'ñ',
        _ => return None,
    })
}

/// One line of at most [`MAX_TEXT`] bytes, without characters that change
/// how the text around them is shown.
fn tidy_text(raw: &str) -> String {
    let disguises = |c: char| {
        c.is_control()
            || matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}')
    };
    let mut out = String::new();
    for word in raw.split_whitespace() {
        let word: String = word.chars().filter(|c| !disguises(*c)).collect();
        if word.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&word);
        if out.len() > MAX_TEXT {
            let mut end = MAX_TEXT - '…'.len_utf8();
            while !out.is_char_boundary(end) {
                end -= 1;
            }
            out.truncate(end);
            out.push('…');
            break;
        }
    }
    out
}

// --------------------------------------------------------------- picture ---

/// The hidden command `ferrixd` runs [`shrink_main`] with.
pub const SHRINK_COMMAND: &str = "shrink-picture";

/// Read a picture from stdin and write its small copy to stdout.
///
/// # Errors
///
/// Fails if it is no picture that is accepted.
pub fn shrink_main() -> anyhow::Result<()> {
    let mut picture = Vec::new();
    std::io::stdin()
        .take(MAX_PICTURE as u64)
        .read_to_end(&mut picture)?;
    let small = shrink_picture(&picture)?;
    std::io::Write::write_all(&mut std::io::stdout(), &small)?;
    Ok(())
}

/// Decode a JPEG, PNG or WebP picture and encode it anew: a JPEG of at most
/// 640×640 pixels, on white, with nothing of the original but its pixels.
///
/// # Errors
///
/// Fails for other formats, and for pictures too large or too small.
pub fn shrink_picture(picture: &[u8]) -> anyhow::Result<Vec<u8>> {
    use image::{DynamicImage, ImageFormat, ImageReader, Rgb, RgbImage};
    let format = image::guess_format(picture)?;
    anyhow::ensure!(
        matches!(
            format,
            ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP
        ),
        "a format that is not accepted"
    );
    let mut reader = ImageReader::with_format(std::io::Cursor::new(picture), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let mut decoded = reader.decode()?;
    anyhow::ensure!(
        decoded.width().min(decoded.height()) >= PICTURE_MIN_SIDE,
        "too small to show"
    );
    if decoded.width().max(decoded.height()) > PICTURE_SIDE {
        decoded = decoded.thumbnail(PICTURE_SIDE, PICTURE_SIDE);
    }
    let rgba = decoded.into_rgba8();
    let flat = RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [r, g, b, a] = rgba.get_pixel(x, y).0;
        let over_white = |c: u8| {
            let (c, a) = (u32::from(c), u32::from(a));
            u8::try_from((c * a + 255 * (255 - a)) / 255).unwrap_or(u8::MAX)
        };
        Rgb([over_white(r), over_white(g), over_white(b)])
    });
    let mut out = std::io::Cursor::new(Vec::new());
    DynamicImage::from(flat).write_to(&mut out, ImageFormat::Jpeg)?;
    Ok(out.into_inner())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_program_that_was_replaced_does_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ferrixd");
        std::fs::write(&path, "one").unwrap();
        let program = Program::at(path.clone());
        assert_eq!(program.checked().unwrap(), path);
        // Of the same size, and as old as the first.
        let written = std::fs::metadata(&path).unwrap().modified().unwrap();
        let other = dir.path().join("other");
        std::fs::write(&other, "two").unwrap();
        let file = std::fs::File::options().write(true).open(&other).unwrap();
        file.set_modified(written).unwrap();
        drop(file);
        if cfg!(unix) {
            std::fs::rename(&other, &path).unwrap();
            assert!(program.checked().is_err());
        }
        std::fs::write(&path, "longer").unwrap();
        assert!(program.checked().is_err());
        assert!(Program::at(path.clone()).checked().is_ok());
        std::fs::remove_file(&path).unwrap();
        assert!(program.checked().is_err());
        assert!(Program::at(PathBuf::new()).checked().is_err());
        assert!(Program::at("ferrixd".into()).checked().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_program_everybody_can_change_does_not_run() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ferrixd");
        std::fs::write(&path, "one").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o757)).unwrap();
        assert!(Program::at(path).checked().is_err());
    }

    #[tokio::test]
    async fn the_configuration_says_what_is_off_limits() {
        let previews = Previews::default();
        let config = LinkPreviewConfig {
            enabled: true,
            blocked_hosts: vec!["1.0.0.1".to_owned()],
            ..Default::default()
        };
        // (Addresses for names: no test needs the DNS.)
        let base = Some("https://9.9.9.9:8443".to_owned());
        previews.set_config(config, base, vec!["9.9.9.10".to_owned()]);
        let fetcher = previews.fetcher.read().clone();
        for host in ["1.0.0.1", "9.9.9.9", "9.9.9.10"] {
            let err = fetcher(format!("https://{host}/"), "text/html", 10).await;
            let err = err.unwrap_err().to_string();
            assert_eq!(err, "the host is off limits", "{host}");
        }
    }

    #[test]
    fn links_are_found_in_a_sentence() {
        for (text, link) in [
            ("see https://a.example/x.", Some("https://a.example/x")),
            (
                "(HTTPS://a.example/x_(y))!",
                Some("https://a.example/x_(y)"),
            ),
            (
                "**https://a.example/a?b=c#frag**",
                Some("https://a.example/a?b=c"),
            ),
            ("\x02https://a.example/\x02 b", Some("https://a.example/")),
            ("https://a.example/a?#b", Some("https://a.example/a")),
            ("([https://a.example/a]))).", Some("https://a.example/a")),
            (
                "\x01ACTION reads https://a.example/z\x01",
                Some("https://a.example/z"),
            ),
            ("https://a.example/ä", Some("https://a.example/%C3%A4")),
            (
                "http://a.example/ then https://b.example/",
                Some("https://b.example/"),
            ),
            ("\x01PING https://a.example/\x01", None),
            ("https://a.example:8443/ https://u:p@a.example/", None),
            ("https://ä.example/ https://", None),
            ("ßẞİ https", None),
        ] {
            assert_eq!(first_link(text).as_deref(), link, "{text:?}");
        }
        assert_eq!(
            first_link(&format!("https://a.example/{}", "x".repeat(2048))),
            None
        );
    }

    /// A long address with other letters is measured as it is requested.
    #[test]
    fn a_link_is_as_long_as_its_request() {
        let long = |n: usize| format!("https://a.example/{}", "ä".repeat(n));
        assert!(first_link(&long(338)).is_some());
        assert_eq!(first_link(&long(339)), None);
    }

    #[test]
    fn a_full_queue_does_not_count_for_the_user() {
        let previews = Previews::default();
        let config = LinkPreviewConfig {
            enabled: true,
            per_minute: 1,
            ..Default::default()
        };
        previews.set_config(config, None, Vec::new());
        let all = previews.queue.clone();
        let full = all.try_acquire_many_owned(QUEUE as u32).unwrap();
        assert!(previews.admit("bob", "https://a.example/").is_none());
        drop(full);
        assert!(previews.admit("bob", "https://a.example/").is_some());
        assert!(previews.admit("bob", "https://a.example/").is_none());
        let free = previews.queue.available_permits();
        assert_eq!(free, QUEUE, "a refused link keeps no place");
    }

    #[test]
    fn addresses_are_joined_and_stay_https() {
        let base = "https://a.example/dir/page?q=/x";
        for (target, joined) in [
            ("/root.png", Some("https://a.example/root.png")),
            ("near.png", Some("https://a.example/dir/near.png")),
            ("?p=2", Some("https://a.example/dir/page?p=2")),
            ("//b.example/i", Some("https://b.example/i")),
            (" https://b.example/i ", Some("https://b.example/i")),
            ("http://b.example/i", None),
            ("https://b.example:8080/i", None),
            ("javascript:x", None),
            ("file:///etc/passwd", None),
        ] {
            assert_eq!(join(base, target).as_deref(), joined, "{target}");
        }
    }

    #[test]
    fn a_page_is_read_like_browsers_do() {
        let page = read_page(
            "<!doctype html><!-- <title>no</title> --><HTML><head>\
             <script>var a = '<title>no</title>'</script >\
             <title lang=en> Plain &amp; simple\n</title><meta charset=utf-8>\
             <meta name=description content='An &lt;old&gt; one'>\
             <META content=\"What it&#8217;s > about \u{202e}\" property=og:description />\
             <meta property=\"og:image\" content=\"/a.png?x=1&amp;y=2\">",
        );
        assert_eq!(page.title.as_deref(), Some("Plain & simple"));
        assert_eq!(page.description.as_deref(), Some("What it’s > about"));
        assert_eq!(page.picture.as_deref(), Some("/a.png?x=1&y=2"));
        let long = read_page(&format!("<title>{}</title>", "ä".repeat(600)));
        let title = long.title.unwrap();
        assert!(title.len() <= MAX_TEXT && title.ends_with("ä…"), "{title}");
        for broken in [
            "<",
            "<meta",
            "<meta a",
            "<meta a='",
            "<meta =",
            "<title",
            "<title>x",
            "<!--",
            "&#x;&;&",
        ] {
            let _ = read_page(broken);
        }
        assert_eq!(read_page("<title>cut o").title.as_deref(), Some("cut o"));
    }

    #[test]
    fn pages_in_unknown_encodings_are_left_alone() {
        assert_eq!(decode("grün".as_bytes(), "text/html").unwrap(), "grün");
        assert_eq!(decode(b"gr\xc3", "text/html").unwrap(), "gr");
        assert_eq!(
            decode(b"gr\xfcn", "text/html; charset=iso-8859-1").unwrap(),
            "grün"
        );
        assert_eq!(decode(b"\x83n\x83", "text/html; charset=shift_jis"), None);
    }

    fn picture(width: u32, height: u32, format: image::ImageFormat) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        let pixels = image::RgbaImage::from_pixel(width, height, image::Rgba([255, 0, 0, 0]));
        let mut picture = image::DynamicImage::from(pixels);
        if format == image::ImageFormat::Jpeg {
            picture = picture.into_rgb8().into();
        }
        picture.write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    #[test]
    fn pictures_are_made_anew() {
        use image::ImageFormat::{Jpeg, Png};
        let small = shrink_picture(&picture(1280, 320, Png)).unwrap();
        assert_eq!(image::guess_format(&small).unwrap(), Jpeg);
        let small = image::load_from_memory(&small).unwrap().into_rgb8();
        assert_eq!(small.dimensions(), (640, 160));
        assert_eq!(
            small.get_pixel(9, 9).0,
            [255, 255, 255],
            "clear becomes white"
        );
        // What follows the picture (or stands in its comments) is gone.
        let mut hidden = picture(64, 64, Jpeg);
        hidden.extend_from_slice(b"<script>alert(1)</script>");
        let clean = shrink_picture(&hidden).unwrap();
        assert!(!clean.windows(8).any(|w| w == b"<script>"));
        for refused in [
            picture(8, 8, Png),
            picture(9000, 32, Png),
            b"<svg xmlns='http://www.w3.org/2000/svg'/>".to_vec(),
            b"GIF89a".to_vec(),
            picture(64, 64, Png)[..60].to_vec(),
        ] {
            assert!(shrink_picture(&refused).is_err());
        }
    }

    #[test]
    fn old_pictures_and_those_beyond_the_quota_go() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let write = |n: u8, age_days: u64| {
            let path = dir.path().join(format!("{n:032x}.jpg"));
            let file = std::fs::File::create(&path).unwrap();
            file.set_len(100).unwrap();
            file.set_modified(now - Duration::from_secs(age_days * 86_400 + 60))
                .unwrap();
            path
        };
        let all: Vec<PathBuf> = (0..4).map(|n| write(n, u64::from(n) * 10)).collect();
        let foreign = dir.path().join("holiday.jpg");
        std::fs::write(&foreign, [0; 500]).unwrap();
        let left = || all.iter().map(|p| p.exists()).collect::<Vec<_>>();
        tidy_directory(dir.path(), 25, 1000, now);
        assert_eq!(left(), [true, true, true, false]);
        tidy_directory(dir.path(), 0, 250, now);
        assert_eq!(left(), [true, true, false, false]);
        assert!(foreign.exists());
    }

    #[test]
    fn a_user_has_a_limit() {
        let previews = Previews::default();
        assert!(
            previews.admit("a", "https://x.example/").is_none(),
            "off by default"
        );
        let config = LinkPreviewConfig {
            enabled: true,
            per_minute: 2,
            ..Default::default()
        };
        previews.set_config(
            config,
            Some("https://chat.example:8080".to_owned()),
            Vec::new(),
        );
        for _ in 0..2 {
            assert!(previews.admit("a", "https://x.example/").is_some());
            assert!(previews.admit("a", "no link").is_none());
        }
        assert!(previews.admit("a", "https://x.example/").is_none());
        assert!(previews.admit("b", "https://x.example/").is_some());
        assert!(
            previews
                .admit("c", "https://chat.example/files/1#key")
                .is_none(),
            "our own"
        );
    }
}
