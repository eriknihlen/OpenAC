//! `snapshot.render`: one image of what the character sees, for an agent.
//!
//! A bridge method of its own (like `bridge.info`), not a session request:
//! the session thread never draws, so the image is made beside it. The
//! request is checked here (size, file), at most one image is made at a
//! time and no more often than every [`MIN_SPACING`], the frame comes from a
//! [`FrameSource`], and the answer is a PNG, in the answer as Base64 or
//! written to the file the request names.
//!
//! The frame source the client runs with, [`OffscreenFrames`], finds the GPU
//! adapter an off-screen frame would be drawn on and refuses with
//! [`NO_GPU`] when there is none. Drawing the frame itself is not built
//! yet: the renderer draws only into an attached window so far, so with a
//! GPU the request is answered with `NOT_YET` and the adapter found.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use ac_host::json::{Node, Value};
use ac_render::offscreen::OffscreenAdapter;
use ac_runtime::agent::{
    Access, AgentError, Method, Param, ParamKind, boolean, codes, integer, object, text,
};
use ac_runtime::session::SessionCommand;

/// The method's name.
pub(crate) const NAME: &str = "snapshot.render";

/// No GPU adapter here can draw the image (a bridge code beside
/// [`ac_runtime::agent::codes`]).
pub(crate) const NO_GPU: i32 = -32020;

/// JSON-RPC's internal error: the frame source answered something wrong.
const INTERNAL: i32 = -32603;

/// The widest image, pixels.
pub(crate) const MAX_WIDTH: u32 = 1920;
/// The tallest image, pixels.
pub(crate) const MAX_HEIGHT: u32 = 1080;
/// The narrowest and lowest image, pixels.
pub(crate) const MIN_SIDE: u32 = 16;
/// The width when the request names none.
pub(crate) const DEFAULT_WIDTH: u32 = 1280;
/// The height when the request names none.
pub(crate) const DEFAULT_HEIGHT: u32 = 720;
/// The shortest time between the starts of two images: an image costs a
/// whole frame of GPU work and the world's loading around the character.
pub(crate) const MIN_SPACING: Duration = Duration::from_secs(2);

const PARAMS: &[Param] = &[
    Param {
        name: "width",
        kind: ParamKind::Integer,
        required: false,
        doc: "Pixels, 16 to 1920; default 1280.",
    },
    Param {
        name: "height",
        kind: ParamKind::Integer,
        required: false,
        doc: "Pixels, 16 to 1080; default 720.",
    },
    Param {
        name: "path",
        kind: ParamKind::Text,
        required: false,
        doc: "Write the PNG to this file (an absolute path ending in .png, in an existing \
              folder, that does not exist yet) and answer the path instead of the image.",
    },
];

/// The method as `bridge.info` and the MCP adapter list it.
pub(crate) static METHOD: Method = Method {
    name: NAME,
    access: Access::Read,
    doc: "One image of what the character sees, drawn off-screen without opening a window: \
          answers {ok, width, height, png_base64}, or {ok, width, height, path} with path. \
          Needs a GPU; one at a time, at most one every 2 s.",
    params: PARAMS,
};

/// What a request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SnapshotRequest {
    pub width: u32,
    pub height: u32,
    /// Where to write the PNG (`None`: in the answer).
    pub path: Option<PathBuf>,
}

fn members(params: Option<&Node>) -> Result<&[ac_host::json::Member], AgentError> {
    match params.map(|p| &p.value) {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Object(members)) => Ok(members),
        Some(_) => Err(AgentError::bad_params("params must be an object")),
    }
}

fn side(
    members: &[ac_host::json::Member],
    name: &str,
    default: u32,
    max: u32,
) -> Result<u32, AgentError> {
    let Some(member) = members.iter().find(|m| m.name == name) else {
        return Ok(default);
    };
    let value = match &member.value.value {
        Value::Number(text) => text.parse::<i64>().ok(),
        _ => None,
    }
    .ok_or_else(|| AgentError::bad_params(format!("{name} must be an integer")))?;
    u32::try_from(value)
        .ok()
        .filter(|v| (MIN_SIDE..=max).contains(v))
        .ok_or_else(|| {
            AgentError::bad_params(format!(
                "{name} must be {MIN_SIDE} to {max} pixels (asked {value})"
            ))
        })
}

/// A file the image may be written to: absolute, `.png`, in a folder that
/// exists, and not there yet (an image never replaces a file).
fn image_path(text: &str) -> Result<PathBuf, AgentError> {
    let path = Path::new(text.trim());
    if !path.is_absolute() {
        return Err(AgentError::bad_params("path must be absolute"));
    }
    if !path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
    {
        return Err(AgentError::bad_params("path must end in .png"));
    }
    if !path.parent().is_some_and(Path::is_dir) {
        return Err(AgentError::bad_params(
            "path must be in a folder that exists",
        ));
    }
    if path.exists() {
        return Err(AgentError::bad_params(
            "path already exists; an image never replaces a file",
        ));
    }
    Ok(path.to_owned())
}

impl SnapshotRequest {
    /// The request `params` (without `session`) make.
    ///
    /// # Errors
    /// A parameter the method does not take, a size outside the limits, or
    /// a file it may not write.
    pub(crate) fn parse(params: Option<&Node>) -> Result<Self, AgentError> {
        let members = members(params)?;
        if let Some(unknown) = members
            .iter()
            .find(|m| !PARAMS.iter().any(|p| p.name == m.name))
        {
            return Err(AgentError::bad_params(format!(
                "{NAME} takes no parameter {}",
                unknown.name
            )));
        }
        let width = side(members, "width", DEFAULT_WIDTH, MAX_WIDTH)?;
        let height = side(members, "height", DEFAULT_HEIGHT, MAX_HEIGHT)?;
        let path = match members.iter().find(|m| m.name == "path") {
            None => None,
            Some(member) => match &member.value.value {
                Value::Null => None,
                Value::String(text) => Some(image_path(text)?),
                _ => return Err(AgentError::bad_params("path must be text")),
            },
        };
        Ok(Self {
            width,
            height,
            path,
        })
    }
}

/// A drawn frame: `width * height` RGBA pixels, row by row, top first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Where frames come from: draws one frame of the session that `session`
/// reaches, `width` by `height` pixels, without the session noticing.
pub(crate) trait FrameSource: Send + Sync {
    /// One frame.
    ///
    /// # Errors
    /// The frame cannot be drawn here; the error says why.
    fn frame(
        &self,
        session: &Sender<SessionCommand>,
        width: u32,
        height: u32,
    ) -> Result<Frame, AgentError>;
}

/// The client's frame source: the GPU adapter an off-screen frame would be
/// drawn on, looked for once, on the first request.
pub(crate) struct OffscreenFrames {
    adapter_override: Option<String>,
    adapter: OnceLock<Result<OffscreenAdapter, String>>,
}

impl OffscreenFrames {
    /// Picks the adapter as the window does (`OPENAC_GPU_ADAPTER`).
    pub(crate) fn from_env() -> Self {
        Self {
            adapter_override: std::env::var(ac_render::gpu::ADAPTER_OVERRIDE_VAR)
                .ok()
                .filter(|v| !v.trim().is_empty()),
            adapter: OnceLock::new(),
        }
    }
}

/// The answer to a request when looking for the adapter found `adapter`.
fn without_drawing(adapter: &Result<OffscreenAdapter, String>) -> AgentError {
    match adapter {
        Err(reason) => AgentError::new(
            NO_GPU,
            format!("no GPU here can draw an image off-screen: {reason}"),
        ),
        Ok(adapter) => AgentError::new(
            codes::NOT_YET,
            format!(
                "drawing an image off-screen is not built yet: the renderer draws only into \
                 an attached window so far (a GPU is here: {}, {}, {})",
                adapter.name, adapter.device_type, adapter.backend
            ),
        ),
    }
}

impl FrameSource for OffscreenFrames {
    fn frame(
        &self,
        _session: &Sender<SessionCommand>,
        _width: u32,
        _height: u32,
    ) -> Result<Frame, AgentError> {
        let adapter = self.adapter.get_or_init(|| {
            ac_render::offscreen::offscreen_adapter(self.adapter_override.as_deref())
        });
        Err(without_drawing(adapter))
    }
}

/// When images were last made.
#[derive(Debug, Default)]
struct Gate {
    drawing: bool,
    last_start: Option<Instant>,
}

/// One image's turn: the gate opens again when it ends, however it ends.
struct Turn<'a>(&'a Mutex<Gate>);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drawing = false;
    }
}

/// `snapshot.render` for every connection of a bridge.
pub(crate) struct Snapshots {
    frames: Box<dyn FrameSource>,
    gate: Mutex<Gate>,
}

impl Snapshots {
    pub(crate) fn new(frames: Box<dyn FrameSource>) -> Self {
        Self {
            frames,
            gate: Mutex::new(Gate::default()),
        }
    }

    /// Takes the one turn there is, at `now`.
    fn begin(&self, now: Instant) -> Result<Turn<'_>, AgentError> {
        let mut gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        if gate.drawing {
            return Err(AgentError::new(
                codes::BUDGET_SPENT,
                "an image is being drawn; one at a time",
            ));
        }
        if let Some(last) = gate.last_start
            && now.saturating_duration_since(last) < MIN_SPACING
        {
            return Err(AgentError::new(
                codes::BUDGET_SPENT,
                format!(
                    "at most one image every {} s; try again shortly",
                    MIN_SPACING.as_secs()
                ),
            ));
        }
        gate.drawing = true;
        gate.last_start = Some(now);
        Ok(Turn(&self.gate))
    }

    /// Answers `snapshot.render` with `params` (without `session`) for the
    /// session `session` reaches, at `now`.
    ///
    /// # Errors
    /// Bad parameters, another image too soon, no GPU, or a file that
    /// cannot be written.
    pub(crate) fn serve(
        &self,
        session: &Sender<SessionCommand>,
        params: Option<&Node>,
        now: Instant,
    ) -> Result<Node, AgentError> {
        let request = SnapshotRequest::parse(params)?;
        let frame = {
            let _turn = self.begin(now)?;
            self.frames.frame(session, request.width, request.height)?
        };
        answer(&request, &frame)
    }
}

/// The answer for `frame`, drawn for `request`.
fn answer(request: &SnapshotRequest, frame: &Frame) -> Result<Node, AgentError> {
    let expected = usize::try_from(u64::from(frame.width) * u64::from(frame.height) * 4).ok();
    if (frame.width, frame.height) != (request.width, request.height)
        || expected != Some(frame.rgba.len())
    {
        return Err(AgentError::new(
            INTERNAL,
            format!(
                "the frame came back {}x{} with {} bytes, not the {}x{} asked",
                frame.width,
                frame.height,
                frame.rgba.len(),
                request.width,
                request.height
            ),
        ));
    }
    let png = ac_bits::png::encode_rgba(frame.width, frame.height, &frame.rgba);
    let image = match &request.path {
        Some(path) => {
            // `create_new`: a file that appeared since the request was read
            // is still never replaced.
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .and_then(|mut file| file.write_all(&png))
                .map_err(|error| {
                    AgentError::new(
                        codes::BAD_PARAMS,
                        format!("cannot write {}: {error}", path.display()),
                    )
                })?;
            ("path", text(&path.display().to_string()))
        }
        None => ("png_base64", text(&base64(&png))),
    };
    Ok(object([
        ("ok", boolean(true)),
        ("width", integer(frame.width)),
        ("height", integer(frame.height)),
        image,
    ]))
}

/// `bytes` in Base64 (RFC 4648, with padding).
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(chunk.get(1).copied().unwrap_or(0)) << 8)
            | u32::from(chunk.get(2).copied().unwrap_or(0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ac_runtime::agent::to_line;
    use std::sync::mpsc;
    use std::sync::{Arc, Barrier};

    fn params(json: &str) -> Node {
        ac_host::json::parse(json.as_bytes()).unwrap()
    }

    fn scratch(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "openac-snapshot-{name}-{}-{nanos}.png",
            std::process::id()
        ))
    }

    /// Draws a frame of one colour, or refuses as a GPU-less computer does.
    struct Painted(Option<[u8; 4]>);

    impl FrameSource for Painted {
        fn frame(
            &self,
            _session: &Sender<SessionCommand>,
            width: u32,
            height: u32,
        ) -> Result<Frame, AgentError> {
            match self.0 {
                None => Err(without_drawing(&Err("no GPU adapter found".into()))),
                Some(colour) => Ok(Frame {
                    width,
                    height,
                    rgba: colour.repeat((width * height) as usize),
                }),
            }
        }
    }

    fn session() -> Sender<SessionCommand> {
        mpsc::channel().0
    }

    fn result_member(node: &Node, name: &str) -> Option<String> {
        match &node.value {
            Value::Object(members) => {
                members
                    .iter()
                    .find(|m| m.name == name)
                    .map(|m| match &m.value.value {
                        Value::String(s) => s.clone(),
                        _ => to_line(&m.value),
                    })
            }
            _ => None,
        }
    }

    #[test]
    fn base64_matches_the_standard_vectors() {
        // RFC 4648, section 10.
        for (plain, coded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), coded, "{plain}");
        }
    }

    #[test]
    fn the_size_defaults_and_is_capped() {
        let request = SnapshotRequest::parse(None).unwrap();
        assert_eq!(
            (request.width, request.height, request.path),
            (DEFAULT_WIDTH, DEFAULT_HEIGHT, None)
        );
        let request = SnapshotRequest::parse(Some(&params(r#"{"width":1920,"height":16}"#)));
        assert_eq!(request.map(|r| (r.width, r.height)), Ok((1920, 16)));
        for bad in [
            r#"{"width":1921}"#,
            r#"{"height":1081}"#,
            r#"{"width":15}"#,
            r#"{"height":0}"#,
            r#"{"width":-5}"#,
            r#"{"width":12.5}"#,
            r#"{"width":"800"}"#,
            r#"{"camera":"fly"}"#,
            r#"[1,2]"#,
        ] {
            let error = SnapshotRequest::parse(Some(&params(bad))).unwrap_err();
            assert_eq!(error.code, codes::BAD_PARAMS, "{bad}: {}", error.message);
        }
    }

    #[test]
    fn a_file_is_only_written_where_it_replaces_nothing() {
        let relative = SnapshotRequest::parse(Some(&params(r#"{"path":"shot.png"}"#)));
        assert!(relative.unwrap_err().message.contains("absolute"));
        let fresh = scratch("fresh");
        let other = fresh.with_extension("jpg");
        let error = SnapshotRequest::parse(Some(&params(&format!(
            r#"{{"path":{}}}"#,
            to_line(&text(&other.display().to_string()))
        ))))
        .unwrap_err();
        assert!(error.message.contains(".png"), "{}", error.message);
        let nowhere = std::env::temp_dir()
            .join("openac-snapshot-no-such-folder")
            .join("a.png");
        let error = SnapshotRequest::parse(Some(&params(&format!(
            r#"{{"path":{}}}"#,
            to_line(&text(&nowhere.display().to_string()))
        ))))
        .unwrap_err();
        assert!(error.message.contains("folder"), "{}", error.message);
        std::fs::write(&fresh, b"keep").unwrap();
        let error = SnapshotRequest::parse(Some(&params(&format!(
            r#"{{"path":{}}}"#,
            to_line(&text(&fresh.display().to_string()))
        ))))
        .unwrap_err();
        assert!(error.message.contains("exists"), "{}", error.message);
        assert_eq!(std::fs::read(&fresh).unwrap(), b"keep");
        let _ = std::fs::remove_file(&fresh);
    }

    #[test]
    fn an_image_answers_as_a_png_in_base64() {
        let snapshots = Snapshots::new(Box::new(Painted(Some([10, 20, 30, 255]))));
        let answer = snapshots
            .serve(
                &session(),
                Some(&params(r#"{"width":16,"height":20}"#)),
                Instant::now(),
            )
            .unwrap();
        assert_eq!(result_member(&answer, "ok").as_deref(), Some("true"));
        assert_eq!(result_member(&answer, "width").as_deref(), Some("16"));
        assert_eq!(result_member(&answer, "height").as_deref(), Some("20"));
        let png = ac_bits::png::encode_rgba(16, 20, &[10, 20, 30, 255].repeat(16 * 20));
        assert_eq!(
            result_member(&answer, "png_base64"),
            Some(base64(&png)),
            "the answer carries the PNG of the frame"
        );
        assert!(base64(&png).starts_with("iVBORw0KGgo"), "a PNG signature");
    }

    #[test]
    fn an_image_with_a_path_is_written_there() {
        let snapshots = Snapshots::new(Box::new(Painted(Some([1, 2, 3, 255]))));
        let path = scratch("written");
        let answer = snapshots
            .serve(
                &session(),
                Some(&params(&format!(
                    r#"{{"width":32,"height":16,"path":{}}}"#,
                    to_line(&text(&path.display().to_string()))
                ))),
                Instant::now(),
            )
            .unwrap();
        assert_eq!(
            result_member(&answer, "path"),
            Some(path.display().to_string())
        );
        assert!(result_member(&answer, "png_base64").is_none());
        let written = std::fs::read(&path).unwrap();
        assert_eq!(
            written,
            ac_bits::png::encode_rgba(32, 16, &[1, 2, 3, 255].repeat(32 * 16))
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn without_a_gpu_the_request_is_refused_with_the_reason() {
        let snapshots = Snapshots::new(Box::new(Painted(None)));
        let error = snapshots
            .serve(&session(), None, Instant::now())
            .unwrap_err();
        assert_eq!(error.code, NO_GPU);
        assert!(
            error.message.contains("no GPU adapter found"),
            "{}",
            error.message
        );
    }

    #[test]
    fn with_a_gpu_the_missing_drawing_says_not_yet() {
        let error = without_drawing(&Ok(OffscreenAdapter {
            name: "Test GPU".into(),
            device_type: "VirtualGpu".into(),
            backend: "Vulkan".into(),
            selection: "automatic".into(),
        }));
        assert_eq!(error.code, codes::NOT_YET);
        assert!(error.message.contains("Test GPU"), "{}", error.message);
    }

    #[test]
    fn images_are_spaced_and_refusals_count() {
        let snapshots = Snapshots::new(Box::new(Painted(None)));
        let start = Instant::now();
        assert_eq!(
            snapshots.serve(&session(), None, start).unwrap_err().code,
            NO_GPU
        );
        let soon = snapshots
            .serve(&session(), None, start + Duration::from_secs(1))
            .unwrap_err();
        assert_eq!(soon.code, codes::BUDGET_SPENT, "{}", soon.message);
        assert_eq!(
            snapshots
                .serve(&session(), None, start + MIN_SPACING)
                .unwrap_err()
                .code,
            NO_GPU
        );
        // Bad parameters take no turn.
        let snapshots = Snapshots::new(Box::new(Painted(None)));
        let bad = snapshots
            .serve(&session(), Some(&params(r#"{"width":9999}"#)), start)
            .unwrap_err();
        assert_eq!(bad.code, codes::BAD_PARAMS);
        assert_eq!(
            snapshots.serve(&session(), None, start).unwrap_err().code,
            NO_GPU
        );
    }

    /// Holds its frame until the test lets it go.
    struct Held {
        started: Arc<Barrier>,
        release: Arc<Barrier>,
    }

    impl FrameSource for Held {
        fn frame(
            &self,
            _session: &Sender<SessionCommand>,
            width: u32,
            height: u32,
        ) -> Result<Frame, AgentError> {
            self.started.wait();
            self.release.wait();
            Ok(Frame {
                width,
                height,
                rgba: vec![0; (width * height * 4) as usize],
            })
        }
    }

    #[test]
    fn one_image_at_a_time() {
        let started = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let snapshots = Arc::new(Snapshots::new(Box::new(Held {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        })));
        let start = Instant::now();
        let drawing = {
            let snapshots = Arc::clone(&snapshots);
            std::thread::spawn(move || {
                snapshots
                    .serve(
                        &session(),
                        Some(&params(r#"{"width":16,"height":16}"#)),
                        start,
                    )
                    .map(|_| ())
            })
        };
        started.wait();
        // Long after the spacing, but the first image is still being drawn.
        let busy = snapshots
            .serve(&session(), None, start + Duration::from_secs(60))
            .unwrap_err();
        assert_eq!(busy.code, codes::BUDGET_SPENT);
        assert!(busy.message.contains("one at a time"), "{}", busy.message);
        release.wait();
        assert_eq!(drawing.join().unwrap(), Ok(()));
    }

    #[test]
    fn a_frame_of_the_wrong_size_is_not_answered() {
        let request = SnapshotRequest {
            width: 16,
            height: 16,
            path: None,
        };
        let short = Frame {
            width: 16,
            height: 16,
            rgba: vec![0; 10],
        };
        assert!(answer(&request, &short).is_err());
        let other = Frame {
            width: 32,
            height: 8,
            rgba: vec![0; 32 * 8 * 4],
        };
        assert!(answer(&request, &other).is_err());
    }

    #[test]
    fn the_method_is_listed_as_read_with_its_parameters() {
        assert_eq!(METHOD.name, NAME);
        assert_eq!(METHOD.access, Access::Read);
        let names: Vec<&str> = METHOD.params.iter().map(|p| p.name).collect();
        assert_eq!(names, ["width", "height", "path"]);
        assert!(METHOD.params.iter().all(|p| !p.required));
        // Not a session request: the session's vocabulary does not have it.
        assert!(ac_runtime::agent::method(NAME).is_none());
    }
}
