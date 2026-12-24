//! The recognition models: where they are downloaded from, how they are
//! checked, and where they are kept.

use std::{
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use futures::{
    AsyncReadExt as _,
    future::{BoxFuture, Either},
};
use http_client::{AsyncBody, HttpClient, http::header::CONTENT_LENGTH};
use parking_lot::Mutex;
use sha2::{Digest as _, Sha256};
use util::{ResultExt as _, i18n::tr};

/// A model Solo can download. The files are the Q8_0 GGUF conversions that
/// handy-computer publishes for transcribe-cpp 0.4.x, pinned by revision.
#[derive(Debug, PartialEq, Eq)]
pub struct ModelInfo {
    pub id: &'static str,
    pub label: &'static str,
    pub repository: &'static str,
    pub revision: &'static str,
    pub file_name: &'static str,
    pub size_bytes: u64,
    pub sha256: &'static str,
    pub license: &'static str,
}

pub const SENSE_VOICE_SMALL: ModelInfo = ModelInfo {
    id: "sense-voice-small",
    label: "SenseVoice Small",
    repository: "handy-computer/SenseVoiceSmall-gguf",
    revision: "4a08b8e900b38a977e32eb08d5d0697d6e72ba04",
    file_name: "SenseVoiceSmall-Q8_0.gguf",
    size_bytes: 252_684_608,
    sha256: "6c759ee4c9748c9b3f7a5a60ca74f0f7e685fb9d45d1378fce7cfd62f59adf29",
    license: "FunASR Model License",
};

pub const WHISPER_LARGE_V3_TURBO: ModelInfo = ModelInfo {
    id: "whisper-large-v3-turbo",
    label: "Whisper large-v3-turbo",
    repository: "handy-computer/whisper-large-v3-turbo-gguf",
    revision: "5eaf945c7978e564bae5b28a5b1639dd93c2bfb1",
    file_name: "whisper-large-v3-turbo-Q8_0.gguf",
    size_bytes: 886_381_760,
    sha256: "b2e30cc286bc9f3aba4db9099fc7403543497c05ce7100d0d83091ddfd25a183",
    license: "MIT",
};

pub const WHISPER_TINY: ModelInfo = ModelInfo {
    id: "whisper-tiny",
    label: "Whisper tiny",
    repository: "handy-computer/whisper-tiny-gguf",
    revision: "6687f30c99641ee265df421e582354adbc8848fc",
    file_name: "whisper-tiny-Q8_0.gguf",
    size_bytes: 45_981_088,
    sha256: "325b9c7997cd1eff81ef709d55766565e71be696130cc3a3d444713798706834",
    license: "Apache-2.0",
};

pub const MODELS: [&ModelInfo; 3] = [&SENSE_VOICE_SMALL, &WHISPER_LARGE_V3_TURBO, &WHISPER_TINY];

/// Where the models are downloaded from, in the order they are tried. The
/// mirror is tried when the first can't be reached (it is often blocked in
/// mainland China); it serves the same files, and the size and SHA-256 are
/// checked whichever one they come from.
pub const MODEL_SOURCES: [&str; 2] = ["huggingface.co", "hf-mirror.com"];

/// How long a download may go without receiving anything (the answer to
/// the request, or more of the file) before it counts as broken off and the
/// next source is tried. Only a silence this long counts: a slow download
/// that keeps receiving goes on however long it takes.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// The clock a download measures silence with. Solo passes its executor's,
/// so that the tests can move time on.
pub trait DownloadClock: Send + Sync {
    /// What time it is.
    fn now(&self) -> Instant;
    /// A future that finishes after `duration`.
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()>;
}

impl ModelInfo {
    /// The address of the file at `source`, one of [`MODEL_SOURCES`].
    pub fn url(&self, source: &str) -> String {
        format!(
            "https://{source}/{}/resolve/{}/{}?download=true",
            self.repository, self.revision, self.file_name
        )
    }

    /// The id this model has in `downloads.allowed` and in the questions of
    /// `net_guard`.
    pub fn component_id(&self) -> String {
        format!("voice-model-{}", self.id)
    }

    pub fn component(&self) -> net_guard::Component {
        net_guard::Component::new(
            self.component_id(),
            format!("{} ({})", self.label, self.size_text()),
            Some("huggingface.co / hf-mirror.com"),
        )
    }

    pub fn size_megabytes(&self) -> u64 {
        megabytes(self.size_bytes)
    }

    pub fn size_text(&self) -> String {
        format!("{} MB", self.size_megabytes())
    }

    pub fn languages(&self) -> &'static str {
        match self.id {
            "sense-voice-small" => tr(
                "Chinese, English, Japanese, Korean, Cantonese",
                "中文、英文、日语、韩语、粤语",
            ),
            "whisper-large-v3-turbo" => tr(
                "99 languages, more accurate, slower",
                "99 种语言，更准，更慢",
            ),
            _ => tr(
                "99 languages, smallest, less accurate",
                "99 种语言，最小，准确率低",
            ),
        }
    }

    pub fn path(&self, directory: &Path) -> PathBuf {
        directory.join(self.id).join(self.file_name)
    }

    /// Whether the file is on disk at the size it should have. The hash is
    /// checked once, when the file is downloaded.
    pub fn is_downloaded(&self, directory: &Path) -> bool {
        std::fs::metadata(self.path(directory))
            .is_ok_and(|metadata| metadata.len() == self.size_bytes)
    }
}

/// Bytes as MB of 10^6 bytes, rounded, as the download sources show them.
/// Every place that shows a size uses this, so they agree.
pub fn megabytes(bytes: u64) -> u64 {
    (bytes + 500_000) / 1_000_000
}

pub fn model_by_id(id: &str) -> Option<&'static ModelInfo> {
    MODELS.iter().copied().find(|model| model.id == id)
}

/// Where the models are kept: Solo's data directory.
pub fn models_directory() -> PathBuf {
    paths::data_dir().join("voice_models")
}

/// Deletes a downloaded model (and a half-finished download of it).
pub fn delete_model(model: &ModelInfo, directory: &Path) -> Result<()> {
    let folder = directory.join(model.id);
    match std::fs::remove_dir_all(&folder) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("deleting {}", folder.display())),
    }
}

/// Removes a half-written download when it is dropped: after a failure, and
/// when the download is cancelled by dropping the task.
struct PartialFile(Option<PathBuf>);

impl Drop for PartialFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take()
            && path.exists()
        {
            std::fs::remove_file(&path).log_err();
        }
    }
}

/// Why a download from one source failed.
#[derive(Debug)]
pub enum DownloadError {
    /// No answer: the connection couldn't be made or timed out, or the
    /// request was refused before it went out.
    Unreachable(anyhow::Error),
    /// The server answered with an error of its own (HTTP 5xx).
    ServerError(u16),
    /// The connection broke while the file was coming in.
    Interrupted(anyhow::Error),
    /// The server refused the file (an HTTP status other than 5xx).
    Refused(u16),
    /// What arrived isn't the model: the size or SHA-256 is wrong. Nothing
    /// of it was kept.
    Mismatch { received: u64 },
    /// The file couldn't be written.
    Disk(std::io::Error),
}

impl DownloadError {
    /// Whether the next source is worth trying: this one couldn't be
    /// reached, had an error or broke off. A file that arrived but is wrong,
    /// and a disk that can't take it, are the same from any source.
    pub fn tries_next_source(&self) -> bool {
        matches!(
            self,
            Self::Unreachable(_) | Self::ServerError(_) | Self::Interrupted(_)
        )
    }
}

impl std::fmt::Display for DownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable(error) => write!(f, "couldn't connect: {error:#}"),
            Self::ServerError(status) => write!(f, "server error HTTP {status}"),
            Self::Interrupted(error) => write!(f, "the download broke off: {error:#}"),
            Self::Refused(status) => write!(f, "HTTP {status}"),
            Self::Mismatch { received } => write!(
                f,
                "the file did not match its size and checksum ({received} bytes received)"
            ),
            Self::Disk(error) => write!(f, "writing the file: {error}"),
        }
    }
}

/// Why a model couldn't be downloaded: what went wrong at each source that
/// was tried, in order.
#[derive(Debug)]
pub struct DownloadFailure {
    pub attempts: Vec<(&'static str, DownloadError)>,
}

impl std::fmt::Display for DownloadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, (source, error)) in self.attempts.iter().enumerate() {
            if index > 0 {
                write!(f, "; ")?;
            }
            write!(f, "{source}: {error}")?;
        }
        Ok(())
    }
}

impl std::error::Error for DownloadFailure {}

impl DownloadFailure {
    /// The message shown to the user, in the interface's language.
    pub fn message(&self) -> String {
        self.message_in(util::i18n::is_chinese())
    }

    /// The message in Chinese or in English.
    pub fn message_in(&self, chinese: bool) -> String {
        let prefix = if chinese {
            "识别模型下载失败："
        } else {
            "Couldn't download the recognition model: "
        };
        let Some((last_source, last_error)) = self.attempts.last() else {
            return if chinese {
                "识别模型下载失败".to_string()
            } else {
                "Couldn't download the recognition model".to_string()
            };
        };
        let reason = match (last_error, chinese) {
            (DownloadError::Mismatch { .. }, true) => {
                "下载的文件和校验值不一致，已删除。再试一次。".to_string()
            }
            (DownloadError::Mismatch { .. }, false) => {
                "the downloaded file didn't match its checksum and was deleted. Try again."
                    .to_string()
            }
            (DownloadError::Disk(error), true) => {
                format!("写不进磁盘（{error}）。检查磁盘空间后再试一次。")
            }
            (DownloadError::Disk(error), false) => format!(
                "it couldn't be written to disk ({error}). Check the free space and try again."
            ),
            (DownloadError::Refused(status), true) => {
                format!("{last_source} 返回 HTTP {status}。")
            }
            (DownloadError::Refused(status), false) => {
                format!("{last_source} answered HTTP {status}.")
            }
            _ => self.network_reason(chinese),
        };
        format!("{prefix}{reason}")
    }

    /// What went wrong when every source tried failed on the network.
    fn network_reason(&self, chinese: bool) -> String {
        let all_unreachable = self
            .attempts
            .iter()
            .all(|(_, error)| matches!(error, DownloadError::Unreachable(_)));
        let advice = if chinese {
            "检查网络或代理后再试一次。"
        } else {
            "Check the network or proxy and try again."
        };
        if all_unreachable {
            let sources: Vec<&str> = self.attempts.iter().map(|(source, _)| *source).collect();
            return if chinese {
                format!("连不上 {}。{advice}", sources.join(" 和 "))
            } else {
                format!("couldn't reach {}. {advice}", sources.join(" or "))
            };
        }
        let parts: Vec<String> = self
            .attempts
            .iter()
            .map(|(source, error)| match (error, chinese) {
                (DownloadError::Unreachable(_), true) => format!("连不上 {source}"),
                (DownloadError::Unreachable(_), false) => format!("couldn't reach {source}"),
                (DownloadError::ServerError(status), true) => {
                    format!("{source} 出错（HTTP {status}）")
                }
                (DownloadError::ServerError(status), false) => {
                    format!("{source} had an error (HTTP {status})")
                }
                (_, true) => format!("从 {source} 下载中断"),
                (_, false) => format!("the download from {source} broke off"),
            })
            .collect();
        if chinese {
            format!("{}。{advice}", parts.join("，"))
        } else {
            format!("{}. {advice}", parts.join(", "))
        }
    }
}

/// Downloads `model` into `directory`, trying [`MODEL_SOURCES`] in order and
/// the next one only when a source can't be reached, has an error or breaks
/// off. `progress` gets the bytes received so far, and 0 when the download
/// starts over from the next source.
///
/// A source that sends nothing for [`STALL_TIMEOUT`], as measured by
/// `clock`, counts as broken off: whether it never answers the request or
/// stops in the middle of the file.
///
/// Dropping the future cancels the download without trying another source.
pub async fn download_model(
    client: Arc<dyn HttpClient>,
    model: &ModelInfo,
    directory: &Path,
    clock: &dyn DownloadClock,
    mut progress: impl FnMut(u64),
) -> Result<PathBuf, DownloadFailure> {
    let mut attempts = Vec::new();
    for (index, source) in MODEL_SOURCES.into_iter().enumerate() {
        if index > 0 {
            progress(0);
        }
        let url = model.url(source);
        let attempt = download_from(client.clone(), model, directory, &url, clock, &mut progress);
        match attempt.await {
            Ok(path) => {
                if index > 0 {
                    log::info!("downloaded the voice model {} from {source}", model.id);
                }
                return Ok(path);
            }
            Err(error) => {
                let next = MODEL_SOURCES.get(index + 1);
                let try_next = error.tries_next_source() && next.is_some();
                if let Some(next) = next.filter(|_| try_next) {
                    log::warn!(
                        "downloading the voice model {} from {source} failed, trying {next}: {error}",
                        model.id
                    );
                }
                attempts.push((source, error));
                if !try_next {
                    break;
                }
            }
        }
    }
    Err(DownloadFailure { attempts })
}

/// Downloads `model` from `url`, giving up when nothing comes for
/// [`STALL_TIMEOUT`]: one timer watches the whole download, from the request
/// to the last byte.
async fn download_from(
    client: Arc<dyn HttpClient>,
    model: &ModelInfo,
    directory: &Path,
    url: &str,
    clock: &dyn DownloadClock,
    progress: &mut impl FnMut(u64),
) -> Result<PathBuf, DownloadError> {
    let heard = Heard {
        last: Mutex::new(clock.now()),
        answered: AtomicBool::new(false),
    };
    let work = fetch(client, model, directory, url, clock, &heard, progress);
    let work = std::pin::pin!(work);
    let watchdog = std::pin::pin!(watch_for_silence(clock, &heard));
    match futures::future::select(work, watchdog).await {
        Either::Left((result, _)) => result,
        Either::Right(((), _)) => {
            let what = if heard.answered.load(Ordering::Relaxed) {
                "nothing came"
            } else {
                "no answer came"
            };
            Err(DownloadError::Interrupted(anyhow::anyhow!(
                "{what} for {} s",
                STALL_TIMEOUT.as_secs()
            )))
        }
    }
}

/// What a download has heard from its source so far.
struct Heard {
    /// When the answer or the last bytes came (or the request went out).
    last: Mutex<Instant>,
    /// Whether the source answered the request.
    answered: AtomicBool,
}

/// Finishes once nothing has been heard for [`STALL_TIMEOUT`]: it sleeps
/// until that much time could have passed since the last bytes, then looks
/// again, so there is one timer at a time however fast the bytes come.
async fn watch_for_silence(clock: &dyn DownloadClock, heard: &Heard) {
    loop {
        let last = *heard.last.lock();
        let quiet = clock.now().saturating_duration_since(last);
        if quiet >= STALL_TIMEOUT {
            return;
        }
        clock.sleep(STALL_TIMEOUT - quiet).await;
    }
}

/// Asks for the file at `url` and writes it into `directory`. The bytes go
/// to a `.part` file that is hashed on the way and only renamed to the final
/// name when its size and SHA-256 match. The answer and each part of the
/// file are noted in `heard`.
async fn fetch(
    client: Arc<dyn HttpClient>,
    model: &ModelInfo,
    directory: &Path,
    url: &str,
    clock: &dyn DownloadClock,
    heard: &Heard,
    progress: &mut impl FnMut(u64),
) -> Result<PathBuf, DownloadError> {
    let target = model.path(directory);
    let folder = target
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| directory.to_path_buf());
    std::fs::create_dir_all(&folder).map_err(DownloadError::Disk)?;
    let partial = target.with_extension("gguf.part");

    let mut response = client
        .get(url, AsyncBody::empty(), true)
        .await
        .map_err(DownloadError::Unreachable)?;
    heard.answered.store(true, Ordering::Relaxed);
    *heard.last.lock() = clock.now();
    let status = response.status();
    if status.is_server_error() {
        return Err(DownloadError::ServerError(status.as_u16()));
    }
    if !status.is_success() {
        return Err(DownloadError::Refused(status.as_u16()));
    }
    let announced_length = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|length| length.to_str().ok())
        .and_then(|length| length.trim().parse::<u64>().ok());

    let mut guard = PartialFile(Some(partial.clone()));
    let mut file = std::fs::File::create(&partial).map_err(DownloadError::Disk)?;
    let mut hasher = Sha256::new();
    let mut received = 0u64;
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        let count = response
            .body_mut()
            .read(&mut buffer)
            .await
            .map_err(|error| DownloadError::Interrupted(error.into()))?;
        if count == 0 {
            break;
        }
        *heard.last.lock() = clock.now();
        let Some(chunk) = buffer.get(..count) else {
            break;
        };
        received += count as u64;
        if received > model.size_bytes {
            return Err(DownloadError::Mismatch { received });
        }
        hasher.update(chunk);
        file.write_all(chunk).map_err(DownloadError::Disk)?;
        progress(received);
    }
    file.flush().map_err(DownloadError::Disk)?;
    drop(file);

    if received < model.size_bytes && announced_length != Some(received) {
        // The connection closed before the whole file came: broken off, not
        // a wrong file (a server that announced this length sent all of
        // what it meant to, and that is checked below).
        return Err(DownloadError::Interrupted(anyhow::anyhow!(
            "the connection closed after {received} of {} bytes",
            model.size_bytes
        )));
    }
    let digest = format!("{:x}", hasher.finalize());
    if received != model.size_bytes || digest != model.sha256 {
        return Err(DownloadError::Mismatch { received });
    }
    std::fs::rename(&partial, &target).map_err(DownloadError::Disk)?;
    guard.0 = None;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_client::FakeHttpClient;
    use parking_lot::Mutex;

    fn test_model(bytes: &[u8]) -> &'static ModelInfo {
        let digest: &'static str =
            Box::leak(format!("{:x}", Sha256::digest(bytes)).into_boxed_str());
        Box::leak(Box::new(ModelInfo {
            id: "test-model",
            label: "Test model",
            repository: "test/test",
            revision: "0",
            file_name: "test.gguf",
            size_bytes: bytes.len() as u64,
            sha256: digest,
            license: "MIT",
        }))
    }

    /// What a source does with a request.
    #[derive(Clone, Copy)]
    enum Serves {
        /// The file, whole.
        File(&'static [u8]),
        /// No connection.
        Nothing,
        /// An HTTP status with no body.
        Status(u16),
        /// The first bytes of the file, then the connection breaks.
        BreaksAfter(&'static [u8], usize),
        /// The first bytes, then nothing more ever comes.
        Stalls,
        /// The first bytes of the file, then the connection closes cleanly;
        /// with the Content-Length of what was sent when `announced`.
        ClosesAfter(&'static [u8], usize, bool),
        /// Takes the request and never answers it.
        NoAnswer,
        /// The whole file, a byte at a time, waiting before each.
        Trickles(&'static [u8]),
    }

    /// A client whose answers depend on the host asked, and that writes
    /// down the hosts in the order they were asked.
    fn sources(first: Serves, mirror: Serves) -> (Arc<dyn HttpClient>, Arc<Mutex<Vec<String>>>) {
        let hosts: Arc<Mutex<Vec<String>>> = Arc::default();
        let client: Arc<dyn HttpClient> = FakeHttpClient::create({
            let hosts = hosts.clone();
            move |request| {
                let host = request.uri().host().unwrap_or_default().to_string();
                hosts.lock().push(host.clone());
                let serves = if host == MODEL_SOURCES[0] {
                    first
                } else {
                    assert_eq!(host, MODEL_SOURCES[1], "only the two sources are asked");
                    mirror
                };
                async move {
                    let builder = http_client::Response::builder();
                    Ok(match serves {
                        Serves::File(bytes) => {
                            builder.status(200).body(AsyncBody::from(bytes.to_vec()))?
                        }
                        Serves::Nothing => {
                            anyhow::bail!(
                                "error sending request for url (https://{host}/...): client error (Connect): operation timed out"
                            )
                        }
                        Serves::Status(status) => builder.status(status).body(AsyncBody::empty())?,
                        Serves::BreaksAfter(bytes, count) => builder
                            .status(200)
                            .body(AsyncBody::from_reader(Breaks(bytes[..count].to_vec())))?,
                        Serves::ClosesAfter(bytes, count, announced) => {
                            let builder = if announced {
                                builder.header("Content-Length", count.to_string())
                            } else {
                                builder
                            };
                            builder
                                .status(200)
                                .body(AsyncBody::from(bytes[..count].to_vec()))?
                        }
                        Serves::Stalls => builder
                            .status(200)
                            .body(AsyncBody::from_reader(Stalls(false)))?,
                        Serves::NoAnswer => return futures::future::pending().await,
                        Serves::Trickles(bytes) => builder
                            .status(200)
                            .body(AsyncBody::from_reader(Trickle::new(bytes)))?,
                    })
                }
            }
        });
        (client, hosts)
    }

    /// A clock whose timers never finish: for sources that answer at once
    /// or not at all.
    struct Stopped;

    impl DownloadClock for Stopped {
        fn now(&self) -> Instant {
            Instant::now()
        }

        fn sleep(&self, _: Duration) -> BoxFuture<'static, ()> {
            Box::pin(futures::future::pending())
        }
    }

    /// A clock whose timers finish at once, moving its time on by as much.
    /// A download that sleeps a hundred times without giving up would never
    /// give up: that fails the test instead of hanging it.
    struct Hurried(Mutex<(Instant, usize)>);

    impl DownloadClock for Hurried {
        fn now(&self) -> Instant {
            self.0.lock().0
        }

        fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
            let mut state = self.0.lock();
            state.0 += duration;
            state.1 += 1;
            assert!(state.1 < 100, "the download never gave up");
            Box::pin(futures::future::ready(()))
        }
    }

    /// A clock whose timers never finish, counting how many were made.
    struct Counting(Mutex<usize>);

    impl DownloadClock for Counting {
        fn now(&self) -> Instant {
            Instant::now()
        }

        fn sleep(&self, _: Duration) -> BoxFuture<'static, ()> {
            *self.0.lock() += 1;
            Box::pin(futures::future::pending())
        }
    }

    fn download(
        client: Arc<dyn HttpClient>,
        model: &ModelInfo,
        directory: &Path,
    ) -> (Result<PathBuf, DownloadFailure>, Vec<u64>) {
        let mut progress = Vec::new();
        let result = futures::executor::block_on(download_model(
            client,
            model,
            directory,
            &Stopped,
            |received| progress.push(received),
        ));
        (result, progress)
    }

    /// Sends its bytes, then fails as a connection that was reset.
    struct Breaks(Vec<u8>);

    impl futures::AsyncRead for Breaks {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buffer: &mut [u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.0.is_empty() {
                return std::task::Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "connection reset",
                )));
            }
            let count = self.0.len().min(buffer.len());
            buffer[..count].copy_from_slice(&self.0[..count]);
            let rest = self.0.split_off(count);
            self.0 = rest;
            std::task::Poll::Ready(Ok(count))
        }
    }

    /// Sends its bytes one at a time, each after a wait (it wakes itself at
    /// once, as bytes coming in from the network would).
    struct Trickle {
        bytes: Vec<u8>,
        waited: bool,
    }

    impl Trickle {
        fn new(bytes: &[u8]) -> Self {
            Self {
                bytes: bytes.to_vec(),
                waited: false,
            }
        }
    }

    impl futures::AsyncRead for Trickle {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buffer: &mut [u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.bytes.is_empty() {
                return std::task::Poll::Ready(Ok(0));
            }
            if !self.waited {
                self.waited = true;
                cx.waker().wake_by_ref();
                return std::task::Poll::Pending;
            }
            self.waited = false;
            buffer[0] = self.bytes.remove(0);
            std::task::Poll::Ready(Ok(1))
        }
    }

    struct Stalls(bool);

    impl futures::AsyncRead for Stalls {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buffer: &mut [u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.0 {
                return std::task::Poll::Pending;
            }
            self.0 = true;
            buffer[..3].copy_from_slice(b"abc");
            std::task::Poll::Ready(Ok(3))
        }
    }

    const BYTES: &[u8] = b"model bytes for the test";

    #[test]
    fn test_catalog_has_the_three_models_with_hashes() {
        assert_eq!(MODELS.len(), 3);
        assert_eq!(MODEL_SOURCES, ["huggingface.co", "hf-mirror.com"]);
        for model in MODELS {
            assert_eq!(model.sha256.len(), 64, "{}", model.id);
            assert!(
                model
                    .url(MODEL_SOURCES[0])
                    .starts_with("https://huggingface.co/handy-computer/")
            );
            assert!(
                model
                    .url(MODEL_SOURCES[1])
                    .starts_with("https://hf-mirror.com/handy-computer/")
            );
            assert!(model.url(MODEL_SOURCES[1]).contains(model.revision));
            // The answers already in `downloads.allowed` keep applying.
            assert_eq!(model.component_id(), format!("voice-model-{}", model.id));
        }
        assert_eq!(
            SENSE_VOICE_SMALL.url(MODEL_SOURCES[1]),
            "https://hf-mirror.com/handy-computer/SenseVoiceSmall-gguf/resolve/4a08b8e900b38a977e32eb08d5d0697d6e72ba04/SenseVoiceSmall-Q8_0.gguf?download=true"
        );
        assert_eq!(
            SENSE_VOICE_SMALL.component().source.as_deref(),
            Some("huggingface.co / hf-mirror.com")
        );
        assert_eq!(SENSE_VOICE_SMALL.size_text(), "253 MB");
        assert_eq!(WHISPER_LARGE_V3_TURBO.size_text(), "886 MB");
        assert_eq!(WHISPER_TINY.size_text(), "46 MB");
    }

    #[test]
    fn test_download_checks_the_hash_and_reports_progress() {
        let directory = tempfile_directory("download-ok");
        let model = test_model(BYTES);
        let (client, hosts) = sources(Serves::File(BYTES), Serves::File(BYTES));
        let (result, progress) = download(client, model, &directory);
        let path = result.expect("download");
        assert_eq!(progress.last(), Some(&(BYTES.len() as u64)));
        assert_eq!(std::fs::read(&path).expect("read"), BYTES);
        assert!(model.is_downloaded(&directory));
        assert!(!path.with_extension("gguf.part").exists());
        assert_eq!(
            *hosts.lock(),
            vec!["huggingface.co"],
            "the mirror isn't asked when the first source works"
        );
        delete_model(model, &directory).expect("delete");
        assert!(!model.is_downloaded(&directory));
    }

    #[test]
    fn test_an_unreachable_source_falls_back_to_the_mirror() {
        let directory = tempfile_directory("download-fallback");
        let model = test_model(BYTES);
        let (client, hosts) = sources(Serves::Nothing, Serves::File(BYTES));
        let (result, progress) = download(client, model, &directory);
        let path = result.expect("downloaded from the mirror");
        assert_eq!(*hosts.lock(), vec!["huggingface.co", "hf-mirror.com"]);
        assert_eq!(std::fs::read(&path).expect("read"), BYTES);
        assert!(model.is_downloaded(&directory));
        assert_eq!(progress.first(), Some(&0));
        assert_eq!(progress.last(), Some(&(BYTES.len() as u64)));
    }

    #[test]
    fn test_a_server_error_falls_back_to_the_mirror() {
        let directory = tempfile_directory("download-5xx");
        let model = test_model(BYTES);
        let (client, hosts) = sources(Serves::Status(503), Serves::File(BYTES));
        let (result, _) = download(client, model, &directory);
        result.expect("downloaded from the mirror");
        assert_eq!(*hosts.lock(), vec!["huggingface.co", "hf-mirror.com"]);
        assert!(model.is_downloaded(&directory));
    }

    #[test]
    fn test_a_download_that_breaks_off_starts_over_from_the_mirror() {
        let directory = tempfile_directory("download-broken");
        let model = test_model(BYTES);
        let (client, hosts) = sources(Serves::BreaksAfter(BYTES, 10), Serves::File(BYTES));
        let (result, progress) = download(client, model, &directory);
        let path = result.expect("downloaded from the mirror");
        assert_eq!(*hosts.lock(), vec!["huggingface.co", "hf-mirror.com"]);
        assert_eq!(std::fs::read(&path).expect("read"), BYTES);
        // 10 bytes from the first source, then back to 0 and the whole file.
        assert_eq!(progress, vec![10, 0, BYTES.len() as u64]);
    }

    #[test]
    fn test_a_refused_file_is_not_asked_of_the_mirror() {
        let directory = tempfile_directory("download-404");
        let model = test_model(BYTES);
        let (client, hosts) = sources(Serves::Status(404), Serves::File(BYTES));
        let (result, _) = download(client, model, &directory);
        let failure = result.expect_err("404 fails");
        assert_eq!(*hosts.lock(), vec!["huggingface.co"]);
        assert!(matches!(
            failure.attempts.as_slice(),
            [("huggingface.co", DownloadError::Refused(404))]
        ));
        assert_eq!(
            failure.message_in(true),
            "识别模型下载失败：huggingface.co 返回 HTTP 404。"
        );
        assert_eq!(
            failure.message_in(false),
            "Couldn't download the recognition model: huggingface.co answered HTTP 404."
        );
        assert!(!model.is_downloaded(&directory));
    }

    #[test]
    fn test_download_with_a_wrong_hash_keeps_nothing() {
        let directory = tempfile_directory("download-bad");
        let model = test_model(b"the expected bytes");
        let (client, hosts) = sources(
            Serves::File(b"the wrong bytes!!!"),
            Serves::File(b"the expected bytes"),
        );
        let (result, _) = download(client, model, &directory);
        let failure = result.expect_err("wrong hash");
        assert_eq!(
            *hosts.lock(),
            vec!["huggingface.co"],
            "a file that arrived wrong is not a network problem"
        );
        assert!(!model.is_downloaded(&directory));
        assert!(!model.path(&directory).exists());
        assert!(!model.path(&directory).with_extension("gguf.part").exists());
        assert_eq!(
            failure.message_in(true),
            "识别模型下载失败：下载的文件和校验值不一致，已删除。再试一次。"
        );
        assert_eq!(
            failure.message_in(false),
            "Couldn't download the recognition model: the downloaded file didn't match its checksum and was deleted. Try again."
        );
    }

    #[test]
    fn test_a_wrong_file_from_the_mirror_keeps_nothing() {
        let directory = tempfile_directory("download-bad-mirror");
        let model = test_model(b"the expected bytes");
        let (client, _) = sources(Serves::Nothing, Serves::File(b"the wrong bytes!!!"));
        let (result, _) = download(client, model, &directory);
        let failure = result.expect_err("wrong hash");
        assert!(matches!(
            failure.attempts.as_slice(),
            [
                ("huggingface.co", DownloadError::Unreachable(_)),
                ("hf-mirror.com", DownloadError::Mismatch { .. })
            ]
        ));
        assert!(!model.path(&directory).exists());
        assert!(!model.path(&directory).with_extension("gguf.part").exists());
        assert!(failure.message_in(true).contains("校验值不一致"));
    }

    #[test]
    fn test_a_file_bigger_than_it_should_be_is_refused_at_once() {
        let directory = tempfile_directory("download-big");
        let model = test_model(b"short");
        let (client, _) = sources(Serves::File(b"much longer than the model"), Serves::Nothing);
        let (result, _) = download(client, model, &directory);
        let failure = result.expect_err("too big");
        assert!(matches!(
            failure.attempts.as_slice(),
            [(_, DownloadError::Mismatch { .. })]
        ));
        assert!(!model.path(&directory).with_extension("gguf.part").exists());
    }

    #[test]
    fn test_when_neither_source_can_be_reached_the_message_names_both() {
        let directory = tempfile_directory("download-none");
        let model = test_model(BYTES);
        let (client, hosts) = sources(Serves::Nothing, Serves::Nothing);
        let (result, _) = download(client, model, &directory);
        let failure = result.expect_err("no source");
        assert_eq!(*hosts.lock(), vec!["huggingface.co", "hf-mirror.com"]);
        assert_eq!(
            failure.message_in(true),
            "识别模型下载失败：连不上 huggingface.co 和 hf-mirror.com。检查网络或代理后再试一次。"
        );
        assert_eq!(
            failure.message_in(false),
            "Couldn't download the recognition model: couldn't reach huggingface.co or hf-mirror.com. Check the network or proxy and try again."
        );
        assert!(
            failure.to_string().contains("operation timed out"),
            "{failure}"
        );
        assert!(!model.path(&directory).with_extension("gguf.part").exists());
    }

    #[test]
    fn test_when_both_sources_fail_differently_the_message_says_how() {
        let directory = tempfile_directory("download-mixed");
        let model = test_model(BYTES);
        let (client, _) = sources(Serves::Status(502), Serves::BreaksAfter(BYTES, 4));
        let (result, _) = download(client, model, &directory);
        let failure = result.expect_err("both failed");
        assert_eq!(
            failure.message_in(true),
            "识别模型下载失败：huggingface.co 出错（HTTP 502），从 hf-mirror.com 下载中断。检查网络或代理后再试一次。"
        );
        assert_eq!(
            failure.message_in(false),
            "Couldn't download the recognition model: huggingface.co had an error (HTTP 502), the download from hf-mirror.com broke off. Check the network or proxy and try again."
        );
    }

    #[test]
    fn test_a_disk_that_cannot_take_the_file_says_so() {
        let directory = tempfile_directory("download-disk");
        let model = test_model(BYTES);
        // A file where the model's folder should go.
        std::fs::write(directory.join(model.id), b"in the way").expect("blocker");
        let (client, hosts) = sources(Serves::File(BYTES), Serves::File(BYTES));
        let (result, _) = download(client, model, &directory);
        let failure = result.expect_err("disk");
        assert!(matches!(
            failure.attempts.as_slice(),
            [(_, DownloadError::Disk(_))]
        ));
        assert!(
            hosts.lock().is_empty(),
            "nothing is asked for that can't be kept"
        );
        assert!(
            failure
                .message_in(true)
                .starts_with("识别模型下载失败：写不进磁盘（"),
            "{}",
            failure.message_in(true)
        );
        assert!(
            failure.message_in(false).starts_with(
                "Couldn't download the recognition model: it couldn't be written to disk ("
            ),
            "{}",
            failure.message_in(false)
        );
    }

    #[test]
    fn test_cancelling_a_download_removes_the_partial_file_and_tries_no_other_source() {
        use futures::FutureExt as _;

        let directory = tempfile_directory("download-cancel");
        let model = test_model(b"the whole model, which never arrives");
        let (client, hosts) = sources(Serves::Stalls, Serves::File(BYTES));
        let download = download_model(client, model, &directory, &Stopped, |_| {});
        // Polled until it waits for more bytes, then dropped, as cancelling does.
        assert!(download.now_or_never().is_none());
        assert!(!model.path(&directory).with_extension("gguf.part").exists());
        assert!(!model.is_downloaded(&directory));
        assert_eq!(*hosts.lock(), vec!["huggingface.co"]);
    }

    #[test]
    fn test_a_connection_closed_early_starts_over_from_the_mirror() {
        let directory = tempfile_directory("download-closed-early");
        let model = test_model(BYTES);
        let (client, hosts) = sources(Serves::ClosesAfter(BYTES, 10, false), Serves::File(BYTES));
        let (result, progress) = download(client, model, &directory);
        let path = result.expect("downloaded from the mirror");
        assert_eq!(*hosts.lock(), vec!["huggingface.co", "hf-mirror.com"]);
        assert_eq!(std::fs::read(&path).expect("read"), BYTES);
        assert_eq!(progress, vec![10, 0, BYTES.len() as u64]);
        assert!(!path.with_extension("gguf.part").exists());
    }

    #[test]
    fn test_when_both_sources_close_early_the_message_says_it_broke_off() {
        let directory = tempfile_directory("download-closed-early-twice");
        let model = test_model(BYTES);
        let (client, _) = sources(
            Serves::ClosesAfter(BYTES, 10, false),
            Serves::ClosesAfter(BYTES, 4, false),
        );
        let (result, _) = download(client, model, &directory);
        let failure = result.expect_err("both closed early");
        assert!(matches!(
            failure.attempts.as_slice(),
            [
                ("huggingface.co", DownloadError::Interrupted(_)),
                ("hf-mirror.com", DownloadError::Interrupted(_))
            ]
        ));
        assert_eq!(
            failure.message_in(true),
            "识别模型下载失败：从 huggingface.co 下载中断，从 hf-mirror.com 下载中断。检查网络或代理后再试一次。"
        );
        assert!(!model.path(&directory).exists());
        assert!(!model.path(&directory).with_extension("gguf.part").exists());
    }

    #[test]
    fn test_a_short_file_that_announced_its_length_is_a_wrong_file() {
        let directory = tempfile_directory("download-short-announced");
        let model = test_model(BYTES);
        let (client, hosts) = sources(Serves::ClosesAfter(BYTES, 10, true), Serves::File(BYTES));
        let (result, _) = download(client, model, &directory);
        let failure = result.expect_err("a different, shorter file");
        assert_eq!(*hosts.lock(), vec!["huggingface.co"]);
        assert!(matches!(
            failure.attempts.as_slice(),
            [(_, DownloadError::Mismatch { received: 10 })]
        ));
        assert!(!model.path(&directory).with_extension("gguf.part").exists());
    }

    #[test]
    fn test_when_neither_source_answers_the_message_says_it_broke_off() {
        let directory = tempfile_directory("download-no-answer");
        let model = test_model(BYTES);
        let (client, hosts) = sources(Serves::NoAnswer, Serves::NoAnswer);
        let clock = Hurried(Mutex::new((Instant::now(), 0)));
        let download = download_model(client, model, &directory, &clock, |_| {});
        let failure = futures::executor::block_on(download).expect_err("neither answered");
        assert_eq!(*hosts.lock(), vec!["huggingface.co", "hf-mirror.com"]);
        assert_eq!(
            failure.to_string(),
            "huggingface.co: the download broke off: no answer came for 30 s; \
             hf-mirror.com: the download broke off: no answer came for 30 s"
        );
        assert_eq!(
            failure.message_in(true),
            "识别模型下载失败：从 huggingface.co 下载中断，从 hf-mirror.com 下载中断。检查网络或代理后再试一次。"
        );
        assert_eq!(
            failure.message_in(false),
            "Couldn't download the recognition model: the download from huggingface.co broke off, the download from hf-mirror.com broke off. Check the network or proxy and try again."
        );
        assert!(!model.path(&directory).with_extension("gguf.part").exists());
    }

    #[test]
    fn test_a_download_keeps_one_timer_however_often_it_waits() {
        let directory = tempfile_directory("download-one-timer");
        let model = test_model(BYTES);
        let (client, _) = sources(Serves::Trickles(BYTES), Serves::Nothing);
        let clock = Counting(Mutex::new(0));
        let download = download_model(client, model, &directory, &clock, |_| {});
        let path = futures::executor::block_on(download).expect("downloaded");
        assert_eq!(std::fs::read(&path).expect("read"), BYTES);
        assert_eq!(*clock.0.lock(), 1, "one timer for the whole download");
    }

    fn tempfile_directory(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("solo-voice-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&directory).ok();
        std::fs::create_dir_all(&directory).expect("directory");
        directory
    }
}
