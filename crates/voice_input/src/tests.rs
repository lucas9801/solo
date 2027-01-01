use std::{
    cell::RefCell,
    rc::Rc,
    sync::atomic::{AtomicUsize, Ordering},
};

use gpui::{BorrowAppContext as _, EmptyView, TestAppContext};
use http_client::{AsyncBody, FakeHttpClient};
use net_guard::{Blocked, Decision};
use settings::SettingsStore;
use sha2::{Digest as _, Sha256};

use super::*;

const SPOKEN: &str = "让 reparent() 拒绝把节点挂到它自己的子孙下面";

struct FakeCapture(Vec<f32>);

impl Capture for FakeCapture {
    fn level(&self) -> f32 {
        0.25
    }

    fn finish(self: Box<Self>) -> Vec<f32> {
        self.0
    }
}

struct FakeRecognizer {
    text: String,
    fail: bool,
}

impl Recognizer for FakeRecognizer {
    fn recognize(&mut self, samples: &[f32]) -> Result<String> {
        assert!(!samples.is_empty());
        if self.fail {
            anyhow::bail!("the engine broke");
        }
        Ok(self.text.clone())
    }
}

struct Fixture {
    voice_input: Entity<VoiceInput>,
    delivered: Rc<RefCell<Vec<String>>>,
    microphones_opened: Arc<AtomicUsize>,
    models_loaded: Arc<AtomicUsize>,
    requests: Arc<AtomicUsize>,
    forgotten: Arc<Mutex<Vec<String>>>,
    directory: PathBuf,
    model: &'static ModelInfo,
}

#[derive(Clone)]
struct Options {
    microphone_connected: bool,
    microphone_denied: bool,
    microphone_works: bool,
    engine_fails: bool,
    model_present: bool,
    rules: Decision,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            microphone_connected: true,
            microphone_denied: false,
            microphone_works: true,
            engine_fails: false,
            model_present: true,
            rules: Decision::Allow,
        }
    }
}

fn test_model(bytes: &'static [u8]) -> &'static ModelInfo {
    let digest: &'static str = Box::leak(format!("{:x}", Sha256::digest(bytes)).into_boxed_str());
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

const MODEL_BYTES: &[u8] = b"pretend this is a model file";

fn fixture(options: Options, cx: &mut TestAppContext) -> Fixture {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let directory = std::env::temp_dir().join(format!(
        "solo-voice-input-test-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::remove_dir_all(&directory).ok();
    let model = test_model(MODEL_BYTES);
    if options.model_present {
        let path = model.path(&directory);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(path, MODEL_BYTES).expect("model file");
    }

    let microphones_opened = Arc::new(AtomicUsize::new(0));
    let models_loaded = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let engine_fails = options.engine_fails;
    let Options {
        microphone_connected,
        microphone_denied,
        microphone_works,
        ..
    } = options;
    let rules = options.rules;
    let forgotten: Arc<Mutex<Vec<String>>> = Arc::default();

    let parts = Parts {
        load_recognizer: Arc::new({
            let models_loaded = models_loaded.clone();
            move |_| {
                models_loaded.fetch_add(1, Ordering::Relaxed);
                Ok(Box::new(FakeRecognizer {
                    text: format!("  {SPOKEN}\n"),
                    fail: engine_fails,
                }))
            }
        }),
        open_capture: Arc::new({
            let microphones_opened = microphones_opened.clone();
            move |_| {
                microphones_opened.fetch_add(1, Ordering::Relaxed);
                if microphone_works {
                    Ok(Box::new(FakeCapture(vec![0.1; 16_000])) as Box<dyn Capture>)
                } else {
                    Err(RecordError::Unavailable("no device".into()))
                }
            }
        }),
        microphone_check: MicrophoneCheck {
            list: Arc::new(move || {
                Ok(microphone_connected
                    .then(|| InputDevice {
                        id: "microphone".to_string(),
                        name: "Microphone".to_string(),
                    })
                    .into_iter()
                    .collect())
            }),
            denied: Arc::new(move || microphone_denied),
        },
        download_rules: Arc::new(move |_| rules),
        download_client: Arc::new(|cx| cx.http_client()),
        remember_download: Arc::new(|_, _| {}),
        forget_download: Arc::new({
            let forgotten = forgotten.clone();
            move |id, _| forgotten.lock().push(id)
        }),
        models_directory: directory.clone(),
    };

    let voice_input = cx.update(|cx| {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        let client = FakeHttpClient::create({
            let requests = requests.clone();
            move |_| {
                let requests = requests.clone();
                async move {
                    requests.fetch_add(1, Ordering::Relaxed);
                    Ok(http_client::Response::builder()
                        .status(200)
                        .body(AsyncBody::from(MODEL_BYTES.to_vec()))?)
                }
            }
        });
        cx.set_http_client(client);
        let voice_input = install(parts, cx);
        voice_input.update(cx, |voice_input, _| {
            voice_input.set_model_override(Some(model))
        });
        voice_input
    });
    Fixture {
        voice_input,
        delivered: Rc::default(),
        microphones_opened,
        models_loaded,
        requests,
        forgotten,
        directory,
        model,
    }
}

impl Fixture {
    fn destination(&self) -> Option<Destination> {
        let delivered = self.delivered.clone();
        Some(Destination {
            origin: self.voice_input.entity_id(),
            view: None,
            deliver: Box::new(move |text, _| delivered.borrow_mut().push(text.to_string())),
        })
    }

    fn press(&self, at: Instant, cx: &mut TestAppContext) {
        let destination = self.destination();
        self.voice_input.update(cx, |voice_input, cx| {
            voice_input.press(at, Some("m".into()), || destination, cx)
        });
        cx.run_until_parked();
    }

    fn release(&self, at: Instant, cx: &mut TestAppContext) {
        self.voice_input
            .update(cx, |voice_input, cx| voice_input.key_up(at, "m", cx));
        cx.run_until_parked();
    }

    fn phase(&self, cx: &mut TestAppContext) -> Phase {
        self.voice_input
            .read_with(cx, |voice_input, _| voice_input.phase().clone())
    }

    fn delivered(&self) -> Vec<String> {
        self.delivered.borrow().clone()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.directory).ok();
    }
}

#[gpui::test]
fn test_default_settings_turn_voice_input_on_with_sense_voice(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        let settings = VoiceInputSettings::get_global(cx);
        assert!(settings.enabled);
        assert_eq!(settings.model_info().id, "sense-voice-small");
        assert_eq!(settings.microphone, None);
        assert!(!is_enabled(cx), "nothing is installed yet");
    });
}

#[gpui::test]
fn test_tap_starts_and_the_second_tap_fills_the_text(cx: &mut TestAppContext) {
    let fixture = fixture(Options::default(), cx);
    let start = Instant::now();

    fixture.press(start, cx);
    assert!(matches!(fixture.phase(cx), Phase::Listening { .. }));
    fixture.release(start + Duration::from_millis(120), cx);
    assert!(matches!(fixture.phase(cx), Phase::Listening { .. }));
    assert!(fixture.delivered().is_empty());

    fixture.press(start + Duration::from_secs(4), cx);
    assert_eq!(fixture.phase(cx), Phase::Idle);
    // Trimmed, and without a line break: nothing sends it.
    assert_eq!(fixture.delivered(), vec![SPOKEN.to_string()]);
    assert_eq!(fixture.microphones_opened.load(Ordering::Relaxed), 1);
}

#[gpui::test]
fn test_hold_listens_until_the_key_comes_up(cx: &mut TestAppContext) {
    let fixture = fixture(Options::default(), cx);
    let start = Instant::now();

    fixture.press(start, cx);
    assert!(matches!(fixture.phase(cx), Phase::Listening { .. }));
    fixture.release(start + Duration::from_millis(900), cx);

    assert_eq!(fixture.phase(cx), Phase::Idle);
    assert_eq!(fixture.delivered(), vec![SPOKEN.to_string()]);
}

#[gpui::test]
fn test_key_repeat_while_held_does_not_stop_the_recording(cx: &mut TestAppContext) {
    let fixture = fixture(Options::default(), cx);
    let start = Instant::now();

    fixture.press(start, cx);
    for step in 1..=10 {
        fixture.press(start + Duration::from_millis(600 + step * 33), cx);
    }
    assert!(matches!(fixture.phase(cx), Phase::Listening { .. }));
    fixture.release(start + Duration::from_millis(1100), cx);
    assert_eq!(fixture.delivered(), vec![SPOKEN.to_string()]);
}

#[gpui::test]
fn test_escape_cancels_and_fills_nothing(cx: &mut TestAppContext) {
    let fixture = fixture(Options::default(), cx);
    let start = Instant::now();

    fixture.press(start, cx);
    fixture.release(start + Duration::from_millis(100), cx);
    fixture
        .voice_input
        .update(cx, |voice_input, cx| voice_input.cancel(cx));
    cx.run_until_parked();

    assert_eq!(fixture.phase(cx), Phase::Idle);
    assert!(fixture.delivered().is_empty());
    assert_eq!(fixture.models_loaded.load(Ordering::Relaxed), 0);

    // The key can be used again afterwards.
    fixture.press(start + Duration::from_secs(5), cx);
    assert!(matches!(fixture.phase(cx), Phase::Listening { .. }));
}

#[gpui::test]
fn test_escape_while_recognizing_drops_the_text(cx: &mut TestAppContext) {
    let fixture = fixture(Options::default(), cx);
    let start = Instant::now();
    fixture.press(start, cx);
    assert!(matches!(fixture.phase(cx), Phase::Listening { .. }));
    // Stopped and cancelled before the engine answers.
    fixture.voice_input.update(cx, |voice_input, cx| {
        voice_input.key_up(start + Duration::from_secs(2), "m", cx);
        assert_eq!(*voice_input.phase(), Phase::Recognizing);
        voice_input.cancel(cx);
    });
    cx.run_until_parked();
    assert!(fixture.delivered().is_empty());
    assert_eq!(fixture.phase(cx), Phase::Idle);
}

#[gpui::test]
fn test_escape_is_used_only_while_voice_input_is_busy(cx: &mut TestAppContext) {
    let fixture = fixture(Options::default(), cx);
    assert!(
        !cx.update(|cx| escape(cx)),
        "idle: Esc belongs to the focused view"
    );

    let start = Instant::now();
    fixture.press(start, cx);
    assert!(matches!(fixture.phase(cx), Phase::Listening { .. }));
    assert!(cx.update(|cx| escape(cx)));
    cx.run_until_parked();
    assert_eq!(fixture.phase(cx), Phase::Idle);
    assert!(fixture.delivered().is_empty());
    assert!(!cx.update(|cx| escape(cx)));
}

#[gpui::test]
fn test_text_goes_to_where_the_recording_started(cx: &mut TestAppContext) {
    let fixture = fixture(Options::default(), cx);
    let start = Instant::now();
    // The place that had the focus when the recording started.
    let target: Rc<RefCell<String>> = Rc::default();
    let other: Rc<RefCell<String>> = Rc::default();
    let destination = Destination {
        origin: fixture.voice_input.entity_id(),
        view: None,
        deliver: Box::new({
            let target = target.clone();
            move |text, _| target.borrow_mut().push_str(text)
        }),
    };
    fixture.voice_input.update(cx, |voice_input, cx| {
        voice_input.press(start, Some("m".into()), || Some(destination), cx)
    });
    cx.run_until_parked();
    fixture.release(start + Duration::from_millis(100), cx);

    // The focus moves; a press somewhere else only stops, and its own
    // destination is not even built.
    let built = Rc::new(RefCell::new(false));
    fixture.voice_input.update(cx, |voice_input, cx| {
        voice_input.press(
            start + Duration::from_secs(5),
            Some("m".into()),
            || {
                *built.borrow_mut() = true;
                Some(Destination {
                    origin: fixture.voice_input.entity_id(),
                    view: None,
                    deliver: Box::new({
                        let other = other.clone();
                        move |text, _| other.borrow_mut().push_str(text)
                    }),
                })
            },
            cx,
        )
    });
    cx.run_until_parked();

    assert_eq!(*target.borrow(), SPOKEN);
    assert!(other.borrow().is_empty());
    assert!(!*built.borrow());
}

#[gpui::test]
fn test_no_microphone_shows_the_notice_and_fills_nothing(cx: &mut TestAppContext) {
    let fixture = fixture(
        Options {
            microphone_connected: false,
            microphone_works: false,
            ..Options::default()
        },
        cx,
    );
    fixture.press(Instant::now(), cx);

    assert_eq!(fixture.phase(cx), Phase::Notice(Notice::NoMicrophone));
    assert!(fixture.delivered().is_empty());
    assert_eq!(fixture.models_loaded.load(Ordering::Relaxed), 0);

    // It says what to do, so it stays until it is closed.
    cx.executor()
        .advance_clock(NOTICE_DURATION + Duration::from_secs(1));
    cx.run_until_parked();
    assert!(
        matches!(fixture.phase(cx), Phase::Notice(_)),
        "{:?}",
        fixture.phase(cx)
    );
    fixture
        .voice_input
        .update(cx, |voice_input, cx| voice_input.dismiss(cx));
    cx.run_until_parked();
    assert_eq!(fixture.phase(cx), Phase::Idle);
}

#[gpui::test]
fn test_without_a_microphone_the_download_is_not_asked_about(cx: &mut TestAppContext) {
    let fixture = fixture(
        Options {
            microphone_connected: false,
            microphone_works: false,
            model_present: false,
            rules: Decision::Ask,
            ..Options::default()
        },
        cx,
    );
    fixture.press(Instant::now(), cx);

    assert!(
        matches!(fixture.phase(cx), Phase::Notice(_)),
        "{:?}",
        fixture.phase(cx)
    );
    assert_eq!(fixture.requests.load(Ordering::Relaxed), 0);
    assert!(fixture.delivered().is_empty());
    // It is looked for, not opened.
    assert_eq!(fixture.microphones_opened.load(Ordering::Relaxed), 0);
}

#[gpui::test]
fn test_without_permission_nothing_is_downloaded_either(cx: &mut TestAppContext) {
    // Even when downloads don't have to be asked about.
    let fixture = fixture(
        Options {
            microphone_denied: true,
            model_present: false,
            rules: Decision::Allow,
            ..Options::default()
        },
        cx,
    );
    fixture.press(Instant::now(), cx);

    assert_eq!(
        fixture.phase(cx),
        Phase::Notice(Notice::MicrophoneNotAllowed)
    );
    assert_eq!(fixture.requests.load(Ordering::Relaxed), 0);
}

#[gpui::test]
fn test_nothing_is_recorded_for_a_view_closed_during_the_download(cx: &mut TestAppContext) {
    for closed in [true, false] {
        let fixture = fixture(
            Options {
                model_present: false,
                ..Options::default()
            },
            cx,
        );
        let window = cx.add_window(|_, _| EmptyView);
        let view = cx.new(|_| ());
        let destination = Destination {
            view: Some(OriginView {
                window: window.into(),
                entity: view.downgrade().into(),
                focus_handle: cx.update(|cx| cx.focus_handle()),
                shows_recording: false,
            }),
            ..fixture.destination().expect("a destination")
        };
        fixture.voice_input.update(cx, |voice_input, cx| {
            voice_input.press(Instant::now(), None, || Some(destination), cx)
        });
        let _open = (!closed).then_some(view);
        cx.run_until_parked();

        assert!(fixture.model.is_downloaded(&fixture.directory));
        assert_eq!(
            matches!(fixture.phase(cx), Phase::Listening { .. }),
            !closed
        );
        assert_eq!(
            fixture.microphones_opened.load(Ordering::Relaxed),
            usize::from(!closed)
        );
    }
}

#[gpui::test]
fn test_a_microphone_that_does_not_open_says_why(cx: &mut TestAppContext) {
    for (microphone_connected, microphone_denied, notice) in [
        (false, false, Notice::NoMicrophone),
        (true, true, Notice::MicrophoneNotAllowed),
        (true, false, Notice::MicrophoneNotOpened),
    ] {
        let fixture = fixture(
            Options {
                microphone_connected,
                microphone_denied,
                microphone_works: false,
                ..Options::default()
            },
            cx,
        );
        fixture.press(Instant::now(), cx);
        assert_eq!(fixture.phase(cx), Phase::Notice(notice));
        assert_eq!(fixture.microphones_opened.load(Ordering::Relaxed), 1);
    }
}

#[gpui::test]
fn test_a_microphone_that_opens_is_not_checked(cx: &mut TestAppContext) {
    // Whatever the registry says: what counts is that it opens.
    let fixture = fixture(
        Options {
            microphone_denied: true,
            ..Options::default()
        },
        cx,
    );
    fixture.press(Instant::now(), cx);
    assert!(matches!(fixture.phase(cx), Phase::Listening { .. }));
}

#[gpui::test]
fn test_nothing_happens_twice_while_the_microphone_is_looked_for(cx: &mut TestAppContext) {
    let options = Options {
        model_present: false,
        rules: Decision::Ask,
        ..Options::default()
    };
    let begin = |fixture: &Fixture, at: Instant, cx: &mut TestAppContext| {
        let destination = fixture.destination();
        fixture.voice_input.update(cx, |voice_input, cx| {
            voice_input.press(at, None, || destination, cx)
        });
    };
    let start = Instant::now();

    // A second press changes nothing: the question is asked once.
    let fixture = fixture(options, cx);
    begin(&fixture, start, cx);
    assert_eq!(fixture.phase(cx), Phase::CheckingMicrophone);
    begin(&fixture, start + Duration::from_secs(2), cx);
    assert_eq!(fixture.phase(cx), Phase::CheckingMicrophone);
    cx.run_until_parked();
    assert_eq!(fixture.phase(cx), Phase::AskDownload);
    fixture
        .voice_input
        .update(cx, |voice_input, cx| voice_input.decline_download(cx));

    // Esc gives it up.
    begin(&fixture, start + Duration::from_secs(4), cx);
    assert!(cx.update(escape));
    cx.run_until_parked();
    assert_eq!(fixture.phase(cx), Phase::Idle);

    // So does turning voice input off.
    begin(&fixture, start + Duration::from_secs(6), cx);
    assert_eq!(fixture.phase(cx), Phase::CheckingMicrophone);
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |content| {
                content.voice_input.get_or_insert_default().enabled = Some(false);
            });
        });
    });
    cx.run_until_parked();
    assert_eq!(fixture.phase(cx), Phase::Idle);
    assert_eq!(fixture.requests.load(Ordering::Relaxed), 0);
}

#[gpui::test]
fn test_escape_goes_to_the_program_while_a_notice_shows(cx: &mut TestAppContext) {
    let fixture = fixture(
        Options {
            microphone_works: false,
            ..Options::default()
        },
        cx,
    );
    let start = Instant::now();
    fixture.press(start, cx);
    fixture.release(start + Duration::from_millis(100), cx);
    assert!(!cx.update(escape));
    assert_eq!(
        fixture.phase(cx),
        Phase::Notice(Notice::MicrophoneNotOpened)
    );

    // The shortcut tries again.
    fixture.press(start + Duration::from_secs(2), cx);
    assert_eq!(fixture.microphones_opened.load(Ordering::Relaxed), 2);
}

#[gpui::test]
fn test_trying_the_download_again_fills_the_same_place(cx: &mut TestAppContext) {
    let fixture = fixture(
        Options {
            model_present: false,
            rules: Decision::Allow,
            ..Options::default()
        },
        cx,
    );
    serve_sources(false, None, cx);
    let start = Instant::now();
    fixture.press(start, cx);
    fixture.release(start + Duration::from_millis(100), cx);
    assert!(matches!(
        fixture.phase(cx),
        Phase::Notice(Notice::DownloadFailed(_))
    ));
    cx.executor()
        .advance_clock(NOTICE_DURATION + Duration::from_secs(1));
    cx.run_until_parked();
    assert!(
        matches!(fixture.phase(cx), Phase::Notice(Notice::DownloadFailed(_))),
        "it stays until it is answered"
    );

    serve_sources(true, None, cx);
    fixture
        .voice_input
        .update(cx, |voice_input, cx| voice_input.retry(cx));
    cx.run_until_parked();
    assert!(fixture.model.is_downloaded(&fixture.directory));
    assert!(matches!(fixture.phase(cx), Phase::Listening { .. }));

    // One press ends it, as after any download.
    fixture.press(start + Duration::from_secs(60), cx);
    assert_eq!(fixture.delivered(), vec![SPOKEN.to_string()]);
}

#[gpui::test]
fn test_only_a_failed_download_can_be_tried_again(cx: &mut TestAppContext) {
    let fixture = fixture(
        Options {
            microphone_works: false,
            ..Options::default()
        },
        cx,
    );
    fixture.press(Instant::now(), cx);
    fixture
        .voice_input
        .update(cx, |voice_input, cx| voice_input.retry(cx));
    cx.run_until_parked();
    assert_eq!(
        fixture.phase(cx),
        Phase::Notice(Notice::MicrophoneNotOpened)
    );
    assert_eq!(fixture.microphones_opened.load(Ordering::Relaxed), 1);
}

#[gpui::test]
fn test_offline_mode_downloads_nothing(cx: &mut TestAppContext) {
    let fixture = fixture(
        Options {
            model_present: false,
            rules: Decision::Block(Blocked::Offline),
            ..Options::default()
        },
        cx,
    );
    fixture.press(Instant::now(), cx);

    let Phase::Notice(Notice::DownloadBlocked(message)) = fixture.phase(cx) else {
        panic!("expected the blocked notice, got {:?}", fixture.phase(cx));
    };
    assert!(
        message.contains("Offline") || message.contains("离线"),
        "{message}"
    );
    assert_eq!(fixture.requests.load(Ordering::Relaxed), 0);
    assert_eq!(fixture.microphones_opened.load(Ordering::Relaxed), 0);
    assert!(!fixture.model.is_downloaded(&fixture.directory));
}

#[gpui::test]
fn test_downloads_off_downloads_nothing(cx: &mut TestAppContext) {
    let fixture = fixture(
        Options {
            model_present: false,
            rules: Decision::Block(Blocked::Never),
            ..Options::default()
        },
        cx,
    );
    fixture.press(Instant::now(), cx);
    assert!(matches!(
        fixture.phase(cx),
        Phase::Notice(Notice::DownloadBlocked(_))
    ));
    assert_eq!(fixture.requests.load(Ordering::Relaxed), 0);
}

#[gpui::test]
fn test_first_use_asks_before_downloading_then_listens(cx: &mut TestAppContext) {
    let fixture = fixture(
        Options {
            model_present: false,
            rules: Decision::Ask,
            ..Options::default()
        },
        cx,
    );
    let start = Instant::now();
    fixture.press(start, cx);

    assert_eq!(fixture.phase(cx), Phase::AskDownload);
    assert_eq!(fixture.requests.load(Ordering::Relaxed), 0);
    // While the question is open the shortcut does nothing more.
    fixture.press(start + Duration::from_secs(2), cx);
    assert_eq!(fixture.phase(cx), Phase::AskDownload);

    fixture
        .voice_input
        .update(cx, |voice_input, cx| voice_input.confirm_download(cx));
    cx.run_until_parked();

    assert_eq!(fixture.requests.load(Ordering::Relaxed), 1);
    assert!(fixture.model.is_downloaded(&fixture.directory));
    assert!(
        matches!(fixture.phase(cx), Phase::Listening { .. }),
        "listening starts once the download is done"
    );
    // The key was let go long ago, so one more press ends the recording.
    fixture.press(start + Duration::from_secs(60), cx);
    assert_eq!(fixture.delivered(), vec![SPOKEN.to_string()]);
}

#[gpui::test]
fn test_declining_the_download_keeps_everything_as_it_was(cx: &mut TestAppContext) {
    let fixture = fixture(
        Options {
            model_present: false,
            rules: Decision::Ask,
            ..Options::default()
        },
        cx,
    );
    fixture.press(Instant::now(), cx);
    fixture
        .voice_input
        .update(cx, |voice_input, cx| voice_input.decline_download(cx));
    cx.run_until_parked();

    assert_eq!(fixture.phase(cx), Phase::Idle);
    assert_eq!(fixture.requests.load(Ordering::Relaxed), 0);
    assert!(fixture.delivered().is_empty());
}

#[gpui::test]
fn test_a_broken_download_fails_without_a_half_file(cx: &mut TestAppContext) {
    let fixture = fixture(
        Options {
            model_present: false,
            rules: Decision::Allow,
            ..Options::default()
        },
        cx,
    );
    // The server sends different bytes than the pinned hash.
    cx.update(|cx| {
        cx.set_http_client(FakeHttpClient::create(|_| async {
            Ok(http_client::Response::builder()
                .status(200)
                .body(AsyncBody::from(b"not the model".to_vec()))?)
        }))
    });
    fixture.press(Instant::now(), cx);

    assert!(matches!(
        fixture.phase(cx),
        Phase::Notice(Notice::DownloadFailed(_))
    ));
    assert!(!fixture.model.is_downloaded(&fixture.directory));
    assert_eq!(fixture.microphones_opened.load(Ordering::Relaxed), 0);
}

#[gpui::test]
fn test_a_failing_engine_shows_a_notice(cx: &mut TestAppContext) {
    let fixture = fixture(
        Options {
            engine_fails: true,
            ..Options::default()
        },
        cx,
    );
    let start = Instant::now();
    fixture.press(start, cx);
    fixture.release(start + Duration::from_secs(2), cx);

    assert!(matches!(
        fixture.phase(cx),
        Phase::Notice(Notice::Failed(_))
    ));
    assert!(fixture.delivered().is_empty());

    // There is nothing to do about it, so it goes away by itself.
    cx.executor()
        .advance_clock(NOTICE_DURATION + Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(fixture.phase(cx), Phase::Idle);
}

#[gpui::test]
fn test_a_recording_that_is_too_short_fills_nothing(cx: &mut TestAppContext) {
    let fixture = fixture(Options::default(), cx);
    cx.update(|cx| {
        fixture.voice_input.update(cx, |voice_input, _| {
            voice_input.open_capture = Arc::new(|_| Ok(Box::new(FakeCapture(vec![0.1; 100]))));
        })
    });
    let start = Instant::now();
    fixture.press(start, cx);
    fixture.release(start + Duration::from_secs(2), cx);

    assert_eq!(fixture.phase(cx), Phase::Notice(Notice::NothingHeard));
    assert!(fixture.delivered().is_empty());
    assert_eq!(fixture.models_loaded.load(Ordering::Relaxed), 0);

    cx.executor()
        .advance_clock(NOTICE_DURATION + Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(fixture.phase(cx), Phase::Idle);
}

#[gpui::test]
fn test_the_model_is_loaded_once_and_unloaded_when_unused(cx: &mut TestAppContext) {
    let fixture = fixture(Options::default(), cx);
    let start = Instant::now();
    assert!(
        !fixture
            .voice_input
            .read_with(cx, |v, _| v.is_model_loaded())
    );

    for round in 0..2u64 {
        let at = start + Duration::from_secs(round * 10);
        fixture.press(at, cx);
        fixture.release(at + Duration::from_secs(1), cx);
    }
    assert_eq!(fixture.delivered().len(), 2);
    assert_eq!(fixture.models_loaded.load(Ordering::Relaxed), 1);
    assert!(
        fixture
            .voice_input
            .read_with(cx, |v, _| v.is_model_loaded())
    );

    cx.executor()
        .advance_clock(IDLE_UNLOAD - Duration::from_secs(10));
    cx.run_until_parked();
    assert!(
        fixture
            .voice_input
            .read_with(cx, |v, _| v.is_model_loaded()),
        "still loaded before the five minutes are over"
    );

    cx.executor().advance_clock(Duration::from_secs(20));
    cx.run_until_parked();
    assert!(
        !fixture
            .voice_input
            .read_with(cx, |v, _| v.is_model_loaded())
    );
}

#[gpui::test]
fn test_turned_off_in_settings_it_does_nothing(cx: &mut TestAppContext) {
    let fixture = fixture(Options::default(), cx);
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |content| {
                content.voice_input.get_or_insert_default().enabled = Some(false);
            });
        });
        assert!(!is_enabled(cx));
    });
    fixture.press(Instant::now(), cx);

    assert_eq!(fixture.phase(cx), Phase::Idle);
    assert_eq!(fixture.microphones_opened.load(Ordering::Relaxed), 0);
}

#[gpui::test]
fn test_without_a_destination_nothing_starts(cx: &mut TestAppContext) {
    let fixture = fixture(Options::default(), cx);
    fixture.voice_input.update(cx, |voice_input, cx| {
        voice_input.press(Instant::now(), Some("m".into()), || None, cx)
    });
    cx.run_until_parked();
    assert_eq!(fixture.phase(cx), Phase::Idle);
    assert_eq!(fixture.microphones_opened.load(Ordering::Relaxed), 0);
}

#[gpui::test]
fn test_the_mic_is_only_open_while_listening(cx: &mut TestAppContext) {
    let fixture = fixture(Options::default(), cx);
    let start = Instant::now();
    fixture.press(start, cx);
    fixture.release(start + Duration::from_secs(2), cx);
    assert!(
        fixture
            .voice_input
            .read_with(cx, |v, _| v.capture.is_none())
    );
    assert_eq!(fixture.microphones_opened.load(Ordering::Relaxed), 1);
}

#[gpui::test]
fn test_clicking_the_button_twice_starts_and_stops(cx: &mut TestAppContext) {
    // The button has no key: the second click is a press while "held".
    let fixture = fixture(Options::default(), cx);
    let start = Instant::now();
    let destination = fixture.destination();
    fixture.voice_input.update(cx, |voice_input, cx| {
        voice_input.press(start, None, || destination, cx)
    });
    cx.run_until_parked();
    assert!(matches!(fixture.phase(cx), Phase::Listening { .. }));

    fixture.voice_input.update(cx, |voice_input, cx| {
        voice_input.press(start + Duration::from_secs(3), None, || None, cx)
    });
    cx.run_until_parked();

    assert_eq!(fixture.phase(cx), Phase::Idle);
    assert_eq!(fixture.delivered(), vec![SPOKEN.to_string()]);
}

#[gpui::test]
fn test_a_cancelled_recognition_still_unloads_the_model(cx: &mut TestAppContext) {
    let fixture = fixture(Options::default(), cx);
    let start = Instant::now();
    fixture.press(start, cx);
    // Stopped and cancelled before the engine answers: it was loaded anyway.
    fixture.voice_input.update(cx, |voice_input, cx| {
        voice_input.key_up(start + Duration::from_secs(2), "m", cx);
        voice_input.cancel(cx);
    });
    cx.run_until_parked();
    assert!(fixture.delivered().is_empty());
    assert!(
        fixture
            .voice_input
            .read_with(cx, |v, _| v.is_model_loaded())
    );

    cx.executor()
        .advance_clock(IDLE_UNLOAD + Duration::from_secs(1));
    cx.run_until_parked();
    assert!(
        !fixture
            .voice_input
            .read_with(cx, |v, _| v.is_model_loaded())
    );
}

#[gpui::test]
fn test_deleting_a_model_cancels_forgets_the_answer_and_removes_the_files(cx: &mut TestAppContext) {
    let fixture = fixture(Options::default(), cx);
    let start = Instant::now();
    fixture.press(start, cx);
    assert!(matches!(fixture.phase(cx), Phase::Listening { .. }));

    let model = fixture.model;
    fixture.voice_input.update(cx, |voice_input, cx| {
        voice_input.delete_downloaded(model, cx)
    });
    cx.run_until_parked();

    assert_eq!(
        fixture.phase(cx),
        Phase::Idle,
        "what was going on is cancelled"
    );
    assert!(!model.is_downloaded(&fixture.directory));
    assert!(!model.path(&fixture.directory).exists());
    assert_eq!(*fixture.forgotten.lock(), vec![model.component_id()]);
    assert!(fixture.delivered().is_empty());
}

#[gpui::test]
fn test_a_recording_stops_by_itself_when_it_is_as_long_as_allowed(cx: &mut TestAppContext) {
    let fixture = fixture(Options::default(), cx);
    fixture.voice_input.update(cx, |voice_input, _| {
        voice_input.set_max_recording(Duration::ZERO)
    });
    let start = Instant::now();
    fixture.press(start, cx);
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.run_until_parked();

    assert_eq!(fixture.phase(cx), Phase::Idle);
    assert_eq!(fixture.delivered(), vec![SPOKEN.to_string()]);
}

#[gpui::test]
fn test_turning_voice_input_off_ends_the_recording(cx: &mut TestAppContext) {
    let fixture = fixture(Options::default(), cx);
    fixture.press(Instant::now(), cx);
    assert!(matches!(fixture.phase(cx), Phase::Listening { .. }));

    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |content| {
                content.voice_input.get_or_insert_default().enabled = Some(false);
            });
        });
    });
    cx.run_until_parked();

    assert_eq!(fixture.phase(cx), Phase::Idle);
    assert!(fixture.delivered().is_empty());
}

/// Makes huggingface.co time out (when `first_reachable` is false) and
/// hf-mirror.com serve `mirror`, and writes down the hosts asked, in order.
fn serve_sources(
    first_reachable: bool,
    mirror: Option<&'static [u8]>,
    cx: &mut TestAppContext,
) -> Arc<Mutex<Vec<String>>> {
    let hosts: Arc<Mutex<Vec<String>>> = Arc::default();
    cx.update(|cx| {
        cx.set_http_client(FakeHttpClient::create({
            let hosts = hosts.clone();
            move |request| {
                let host = request.uri().host().unwrap_or_default().to_string();
                hosts.lock().push(host.clone());
                let bytes = if host == "huggingface.co" && first_reachable {
                    Some(MODEL_BYTES)
                } else if host == "hf-mirror.com" {
                    mirror
                } else {
                    None
                };
                async move {
                    match bytes {
                        Some(bytes) => Ok(http_client::Response::builder()
                            .status(200)
                            .body(AsyncBody::from(bytes.to_vec()))?),
                        None => anyhow::bail!(
                            "error sending request for url (https://{host}/): client error (Connect): operation timed out"
                        ),
                    }
                }
            }
        }))
    });
    hosts
}

#[gpui::test]
fn test_when_huggingface_cannot_be_reached_the_model_comes_from_the_mirror(
    cx: &mut TestAppContext,
) {
    // The defaults: nothing allowed yet, so the real rules ask first.
    let fixture = fixture(
        Options {
            model_present: false,
            ..Options::default()
        },
        cx,
    );
    fixture.voice_input.update(cx, |voice_input, _| {
        voice_input.download_rules = download_rules()
    });
    let hosts = serve_sources(false, Some(MODEL_BYTES), cx);
    let start = Instant::now();
    fixture.press(start, cx);
    assert_eq!(fixture.phase(cx), Phase::AskDownload);
    assert!(
        hosts.lock().is_empty(),
        "nothing is downloaded before the answer"
    );

    fixture
        .voice_input
        .update(cx, |voice_input, cx| voice_input.confirm_download(cx));
    cx.run_until_parked();

    assert_eq!(*hosts.lock(), vec!["huggingface.co", "hf-mirror.com"]);
    assert!(fixture.model.is_downloaded(&fixture.directory));
    assert!(matches!(fixture.phase(cx), Phase::Listening { .. }));
    fixture.press(start + Duration::from_secs(60), cx);
    assert_eq!(fixture.delivered(), vec![SPOKEN.to_string()]);
}

#[gpui::test]
fn test_when_neither_source_can_be_reached_the_notice_says_why(cx: &mut TestAppContext) {
    let fixture = fixture(
        Options {
            model_present: false,
            rules: Decision::Allow,
            ..Options::default()
        },
        cx,
    );
    let hosts = serve_sources(false, None, cx);
    fixture.press(Instant::now(), cx);

    assert_eq!(*hosts.lock(), vec!["huggingface.co", "hf-mirror.com"]);
    let Phase::Notice(Notice::DownloadFailed(message)) = fixture.phase(cx) else {
        panic!("expected the failure notice, got {:?}", fixture.phase(cx));
    };
    let expected = if util::i18n::is_chinese() {
        "连不上 huggingface.co 和 hf-mirror.com。检查网络或代理后再试一次。"
    } else {
        "Couldn't reach huggingface.co or hf-mirror.com. Check the network or proxy and try again."
    };
    assert_eq!(message, expected);
    assert!(!fixture.model.is_downloaded(&fixture.directory));
    assert_eq!(fixture.microphones_opened.load(Ordering::Relaxed), 0);
}

#[gpui::test]
fn test_offline_mode_asks_neither_source(cx: &mut TestAppContext) {
    let fixture = fixture(
        Options {
            model_present: false,
            rules: Decision::Block(Blocked::Offline),
            ..Options::default()
        },
        cx,
    );
    let hosts = serve_sources(true, Some(MODEL_BYTES), cx);
    fixture.press(Instant::now(), cx);
    assert!(matches!(
        fixture.phase(cx),
        Phase::Notice(Notice::DownloadBlocked(_))
    ));
    assert!(hosts.lock().is_empty());
}

#[gpui::test]
fn test_cancelling_the_download_does_not_try_the_mirror(cx: &mut TestAppContext) {
    struct Stalls;

    impl futures::AsyncRead for Stalls {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &mut [u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Pending
        }
    }

    let fixture = fixture(
        Options {
            model_present: false,
            rules: Decision::Allow,
            ..Options::default()
        },
        cx,
    );
    let hosts: Arc<Mutex<Vec<String>>> = Arc::default();
    cx.update(|cx| {
        cx.set_http_client(FakeHttpClient::create({
            let hosts = hosts.clone();
            move |request| {
                hosts
                    .lock()
                    .push(request.uri().host().unwrap_or_default().to_string());
                async move {
                    Ok(http_client::Response::builder()
                        .status(200)
                        .body(AsyncBody::from_reader(Stalls))?)
                }
            }
        }))
    });
    fixture.press(Instant::now(), cx);
    assert!(matches!(fixture.phase(cx), Phase::Downloading { .. }));

    assert!(cx.update(escape), "Esc cancels the download");
    cx.run_until_parked();

    assert_eq!(fixture.phase(cx), Phase::Idle);
    assert_eq!(*hosts.lock(), vec!["huggingface.co"]);
    let partial = fixture
        .model
        .path(&fixture.directory)
        .with_extension("gguf.part");
    assert!(!partial.exists());
    assert!(!fixture.model.is_downloaded(&fixture.directory));
}

/// A response body the test feeds: it waits for bytes until they are pushed
/// or it is closed.
#[derive(Clone, Default)]
struct Feed(Arc<Mutex<FeedState>>);

#[derive(Default)]
struct FeedState {
    chunks: std::collections::VecDeque<Vec<u8>>,
    closed: bool,
    waker: Option<std::task::Waker>,
}

impl Feed {
    fn push(&self, bytes: &[u8]) {
        let mut state = self.0.lock();
        state.chunks.push_back(bytes.to_vec());
        if let Some(waker) = state.waker.take() {
            waker.wake();
        }
    }

    fn close(&self) {
        let mut state = self.0.lock();
        state.closed = true;
        if let Some(waker) = state.waker.take() {
            waker.wake();
        }
    }
}

impl futures::AsyncRead for Feed {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buffer: &mut [u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let mut state = self.0.lock();
        if let Some(chunk) = state.chunks.pop_front() {
            let count = chunk.len().min(buffer.len());
            buffer[..count].copy_from_slice(&chunk[..count]);
            if count < chunk.len() {
                state.chunks.push_front(chunk[count..].to_vec());
            }
            return std::task::Poll::Ready(Ok(count));
        }
        if state.closed {
            return std::task::Poll::Ready(Ok(0));
        }
        state.waker = Some(cx.waker().clone());
        std::task::Poll::Pending
    }
}

/// huggingface.co answers with `first` as the body, hf-mirror.com with the
/// whole model. Returns the hosts asked, in order.
fn serve_feed_then_mirror(first: Feed, cx: &mut TestAppContext) -> Arc<Mutex<Vec<String>>> {
    let hosts: Arc<Mutex<Vec<String>>> = Arc::default();
    cx.update(|cx| {
        cx.set_http_client(FakeHttpClient::create({
            let hosts = hosts.clone();
            move |request| {
                let host = request.uri().host().unwrap_or_default().to_string();
                hosts.lock().push(host.clone());
                let first = first.clone();
                async move {
                    let builder = http_client::Response::builder().status(200);
                    Ok(if host == "huggingface.co" {
                        builder.body(AsyncBody::from_reader(first))?
                    } else {
                        builder.body(AsyncBody::from(MODEL_BYTES.to_vec()))?
                    })
                }
            }
        }))
    });
    hosts
}

/// The progress the download card shows, every time it changes.
fn record_progress(fixture: &Fixture, cx: &mut TestAppContext) -> Rc<RefCell<Vec<u64>>> {
    let shown: Rc<RefCell<Vec<u64>>> = Rc::default();
    cx.update(|cx| {
        let shown = shown.clone();
        cx.observe(&fixture.voice_input, move |voice_input, cx| {
            if let Phase::Downloading { received, .. } = voice_input.read(cx).phase() {
                let mut shown = shown.borrow_mut();
                if shown.last() != Some(received) {
                    shown.push(*received);
                }
            }
        })
        .detach();
    });
    shown
}

#[gpui::test]
fn test_a_download_that_goes_quiet_moves_to_the_mirror(cx: &mut TestAppContext) {
    let fixture = fixture(
        Options {
            model_present: false,
            rules: Decision::Allow,
            ..Options::default()
        },
        cx,
    );
    let feed = Feed::default();
    // The connection is made and a little comes, then nothing more.
    feed.push(&MODEL_BYTES[..10]);
    let hosts = serve_feed_then_mirror(feed, cx);
    let shown = record_progress(&fixture, cx);
    fixture.press(Instant::now(), cx);

    assert_eq!(
        fixture.phase(cx),
        Phase::Downloading {
            received: 10,
            total: MODEL_BYTES.len() as u64
        }
    );
    cx.executor()
        .advance_clock(STALL_TIMEOUT - Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(*hosts.lock(), vec!["huggingface.co"], "not yet");

    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert_eq!(*hosts.lock(), vec!["huggingface.co", "hf-mirror.com"]);
    assert!(fixture.model.is_downloaded(&fixture.directory));
    assert!(matches!(fixture.phase(cx), Phase::Listening { .. }));
    // The mirror's download started over from 0.
    assert_eq!(*shown.borrow(), vec![0, 10, 0, MODEL_BYTES.len() as u64]);
}

#[gpui::test]
fn test_a_slow_download_that_keeps_coming_is_not_cut_off(cx: &mut TestAppContext) {
    let fixture = fixture(
        Options {
            model_present: false,
            rules: Decision::Allow,
            ..Options::default()
        },
        cx,
    );
    let feed = Feed::default();
    let hosts = serve_feed_then_mirror(feed.clone(), cx);
    fixture.press(Instant::now(), cx);
    // A few bytes every 20 seconds: much longer than the stall timeout in
    // all, but never quiet for that long.
    for chunk in MODEL_BYTES.chunks(4) {
        cx.executor().advance_clock(Duration::from_secs(20));
        cx.run_until_parked();
        feed.push(chunk);
        cx.run_until_parked();
    }
    feed.close();
    cx.run_until_parked();

    assert_eq!(*hosts.lock(), vec!["huggingface.co"]);
    assert!(fixture.model.is_downloaded(&fixture.directory));
    assert!(matches!(fixture.phase(cx), Phase::Listening { .. }));
}

#[gpui::test]
fn test_when_the_mirror_goes_quiet_too_the_notice_says_it_broke_off(cx: &mut TestAppContext) {
    let fixture = fixture(
        Options {
            model_present: false,
            rules: Decision::Allow,
            ..Options::default()
        },
        cx,
    );
    let hosts: Arc<Mutex<Vec<String>>> = Arc::default();
    cx.update(|cx| {
        cx.set_http_client(FakeHttpClient::create({
            let hosts = hosts.clone();
            move |request| {
                hosts
                    .lock()
                    .push(request.uri().host().unwrap_or_default().to_string());
                let feed = Feed::default();
                feed.push(&MODEL_BYTES[..5]);
                async move {
                    Ok(http_client::Response::builder()
                        .status(200)
                        .body(AsyncBody::from_reader(feed))?)
                }
            }
        }))
    });
    fixture.press(Instant::now(), cx);
    cx.executor()
        .advance_clock(STALL_TIMEOUT + Duration::from_secs(1));
    cx.run_until_parked();
    cx.executor()
        .advance_clock(STALL_TIMEOUT + Duration::from_secs(1));
    cx.run_until_parked();

    assert_eq!(*hosts.lock(), vec!["huggingface.co", "hf-mirror.com"]);
    let Phase::Notice(Notice::DownloadFailed(message)) = fixture.phase(cx) else {
        panic!("expected the failure notice, got {:?}", fixture.phase(cx));
    };
    let expected = if util::i18n::is_chinese() {
        "从 huggingface.co 下载中断，从 hf-mirror.com 下载中断。检查网络或代理后再试一次。"
    } else {
        "The download from huggingface.co broke off, the download from hf-mirror.com broke off. Check the network or proxy and try again."
    };
    assert_eq!(message, expected);
    let partial = fixture
        .model
        .path(&fixture.directory)
        .with_extension("gguf.part");
    assert!(!partial.exists());
}

/// huggingface.co takes the request and never answers it; hf-mirror.com
/// serves the model when `mirror_answers`, and does the same otherwise.
/// Returns the hosts asked, in order.
fn serve_no_answer(mirror_answers: bool, cx: &mut TestAppContext) -> Arc<Mutex<Vec<String>>> {
    let hosts: Arc<Mutex<Vec<String>>> = Arc::default();
    cx.update(|cx| {
        cx.set_http_client(FakeHttpClient::create({
            let hosts = hosts.clone();
            move |request| {
                let host = request.uri().host().unwrap_or_default().to_string();
                hosts.lock().push(host.clone());
                async move {
                    if host == "huggingface.co" || !mirror_answers {
                        return futures::future::pending().await;
                    }
                    Ok(http_client::Response::builder()
                        .status(200)
                        .body(AsyncBody::from(MODEL_BYTES.to_vec()))?)
                }
            }
        }))
    });
    hosts
}

#[gpui::test]
fn test_a_source_that_never_answers_moves_to_the_mirror(cx: &mut TestAppContext) {
    let fixture = fixture(
        Options {
            model_present: false,
            rules: Decision::Allow,
            ..Options::default()
        },
        cx,
    );
    let hosts = serve_no_answer(true, cx);
    fixture.press(Instant::now(), cx);
    assert_eq!(
        fixture.phase(cx),
        Phase::Downloading {
            received: 0,
            total: MODEL_BYTES.len() as u64
        }
    );

    cx.executor()
        .advance_clock(STALL_TIMEOUT - Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(*hosts.lock(), vec!["huggingface.co"], "not yet");
    assert!(matches!(fixture.phase(cx), Phase::Downloading { .. }));

    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert_eq!(*hosts.lock(), vec!["huggingface.co", "hf-mirror.com"]);
    assert!(fixture.model.is_downloaded(&fixture.directory));
    assert!(matches!(fixture.phase(cx), Phase::Listening { .. }));
}

#[gpui::test]
fn test_when_neither_source_answers_the_notice_says_it_broke_off(cx: &mut TestAppContext) {
    let fixture = fixture(
        Options {
            model_present: false,
            rules: Decision::Allow,
            ..Options::default()
        },
        cx,
    );
    let hosts = serve_no_answer(false, cx);
    fixture.press(Instant::now(), cx);
    // The clock stops at each timer on the way: huggingface.co is given up
    // at exactly 30 s, and the mirror's own 30 s count from there.
    cx.executor().advance_clock(STALL_TIMEOUT);
    cx.run_until_parked();
    assert_eq!(*hosts.lock(), vec!["huggingface.co", "hf-mirror.com"]);
    cx.executor()
        .advance_clock(STALL_TIMEOUT - Duration::from_secs(1));
    cx.run_until_parked();
    assert!(
        matches!(fixture.phase(cx), Phase::Downloading { .. }),
        "the mirror has its own 30 s"
    );
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();

    let Phase::Notice(Notice::DownloadFailed(message)) = fixture.phase(cx) else {
        panic!("expected the failure notice, got {:?}", fixture.phase(cx));
    };
    let expected = if util::i18n::is_chinese() {
        "从 huggingface.co 下载中断，从 hf-mirror.com 下载中断。检查网络或代理后再试一次。"
    } else {
        "The download from huggingface.co broke off, the download from hf-mirror.com broke off. Check the network or proxy and try again."
    };
    assert_eq!(message, expected);
    assert!(!fixture.model.is_downloaded(&fixture.directory));
}
