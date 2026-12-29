//! What Argos' engine process and its clients say to each other.
//!
//! The engine is a process of its own: `argos serve` speaks JSON-RPC 2.0 over
//! its standard streams, and whatever wants a recovery from it, the window or
//! a script, is a client. A client links this crate and not the engine, and
//! this crate depends on nothing in the workspace. That is what keeps recovery
//! out of the window: it could not call any (`A-SHELL-NO-DOMAIN`).
//!
//! ```text
//! client → {"jsonrpc":"2.0","id":1,"method":"handshake","params":{"schema":12}}
//! engine → {"jsonrpc":"2.0","id":1,"result":{"schema":12,"toolVersion":"0.1.0"}}
//! client → {"jsonrpc":"2.0","id":2,"method":"scan.start","params":{…}}
//! engine → {"jsonrpc":"2.0","id":2,"result":{"source":"…","out":"…"}}
//! engine → {"method":"progress","params":{"stage":"carve","unit":"bytes",…}}
//! engine → {"method":"finished","params":{…}}
//! ```
//!
//! One message is one line, so a person can read the traffic; `serde_json`
//! never writes a bare newline inside a value. Progress is pushed, and no call
//! fetches it (`A-EVENTS-NOT-POLLING`). No message carries recovered bytes:
//! artifacts and previews stay files in the session directory
//! (`A-DTO-VERSIONED`).
//!
//! Nothing here panics on what it reads. The other side may have been killed
//! halfway through a line, or may not be Argos at all.

#![forbid(unsafe_code)]
#![deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]

pub mod dto;

use serde::{Deserialize, Serialize};

/// Version of this wire format, agreed in the handshake before anything else.
///
/// It goes up whenever a client of the previous version could misread this
/// one: a field removed or renamed, a meaning changed. An optional field does
/// not raise it, because a client that ignores it reads the rest correctly.
pub const SCHEMA_VERSION: u32 = 12;

/// The JSON-RPC version every message carries.
const JSONRPC: &str = "2.0";

/// Writes `message` as the line it travels as, newline included.
///
/// # Errors
///
/// Fails when the message cannot be serialized, which for these types means a
/// number that is not finite.
pub fn line(message: &impl Serialize) -> Result<String, serde_json::Error> {
    let mut text = serde_json::to_string(message)?;
    text.push('\n');
    Ok(text)
}

/// One call from a client to the engine.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Request {
    /// Always `"2.0"`.
    pub jsonrpc: String,
    /// Which answer belongs to this call.
    pub id: Option<u64>,
    /// The method, and its parameters.
    #[serde(flatten)]
    pub call: Call,
}

impl Request {
    /// A request for `call`, answered under `id`.
    #[must_use]
    pub fn new(id: u64, call: Call) -> Self {
        Self {
            jsonrpc: JSONRPC.to_owned(),
            id: Some(id),
            call,
        }
    }
}

/// Every method a client may call, with its parameters.
///
/// An enum and not a name in a string, so that a method the engine does not
/// have is refused when the line is read.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "method", content = "params", rename_all = "camelCase")]
pub enum Call {
    /// Agree on the wire format. The first call of a connection.
    Handshake {
        /// The version the client speaks.
        schema: u32,
    },
    /// List the media this machine exposes.
    #[serde(rename = "devices.list")]
    DevicesList,
    /// Start a scan. An engine process reads one medium at a time.
    #[serde(rename = "scan.start")]
    ScanStart(Box<dto::ScanRequest>),
    /// Suspend the running scan. It says when it has.
    #[serde(rename = "scan.pause")]
    ScanPause,
    /// Resume a paused scan.
    #[serde(rename = "scan.resume")]
    ScanResume,
    /// Stop the running scan or copy, keeping what it has written.
    #[serde(rename = "scan.cancel")]
    ScanCancel,
    /// Copy a medium into a raw image, so that a scan can read a file instead
    /// of a disk that may be failing.
    #[serde(rename = "acquire.start")]
    AcquireStart {
        /// Block device or image file to copy, opened read-only.
        source: String,
        /// Path of the raw image to create, or of an unfinished one of this medium to go on
        /// with. Any other file there is left as it is, and the call fails.
        to: String,
    },
}

/// One answer from the engine to a client.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Response {
    /// Always `"2.0"`.
    pub jsonrpc: String,
    /// The request this answers.
    pub id: Option<u64>,
    /// What the call produced.
    #[serde(flatten)]
    pub outcome: Outcome,
}

impl Response {
    /// The answer to a call that succeeded.
    #[must_use]
    pub fn ok(id: Option<u64>, reply: Reply) -> Self {
        Self {
            jsonrpc: JSONRPC.to_owned(),
            id,
            outcome: Outcome::Result(Box::new(reply)),
        }
    }

    /// The answer to a call that failed.
    #[must_use]
    pub fn failed(id: Option<u64>, code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: JSONRPC.to_owned(),
            id,
            outcome: Outcome::Error(Failure {
                code: code as i32,
                message: message.into(),
            }),
        }
    }
}

/// What a response carries: a result or an error, never both.
///
/// Both variants wrap a type of their own because this enum is flattened into
/// [`Response`]. Fields written here would be nested under the variant's name,
/// as `{"error":{"error":{…}}}`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum Outcome {
    /// The call succeeded.
    #[serde(rename = "result")]
    Result(Box<Reply>),
    /// The call failed.
    #[serde(rename = "error")]
    Error(Failure),
}

/// What a successful call produced.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Reply {
    /// Answer to a handshake.
    Hello(dto::Hello),
    /// Answer to `devices.list`.
    Inventory(Box<dto::Inventory>),
    /// Answer to `scan.start`.
    Started(dto::ScanStarted),
    /// Answer to `acquire.start`.
    Acquiring(dto::AcquireStarted),
    /// Answer to a call that produces nothing but success.
    Done(Done),
}

/// The reply of a call with no value to return.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct Done {
    /// Always true. An empty reply would be `null`, which `untagged` cannot
    /// tell from a missing field.
    pub done: bool,
}

impl Done {
    /// The only value this type has.
    #[must_use]
    pub fn new() -> Self {
        Self { done: true }
    }
}

/// A failed call.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Failure {
    /// One of [`ErrorCode`].
    pub code: i32,
    /// What went wrong, for a person to read. Never recovered content, nor a
    /// recovered file name (`A-NO-CONTENT-IN-LOGS`).
    pub message: String,
}

/// Why a call failed, so that a client can tell "you sent nonsense" from "the
/// medium refused" without reading the message.
///
/// The first two are JSON-RPC's own. Its codes for an unknown method and for
/// wrong parameters are missing because both fail to become a [`Call`], which
/// is an [`InvalidRequest`](Self::InvalidRequest).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum ErrorCode {
    /// The line was not a request at all.
    Parse = -32700,
    /// The line was a request this version does not understand.
    InvalidRequest = -32600,
    /// The client speaks another version.
    SchemaMismatch = -32000,
    /// A call arrived before the handshake.
    NotReady = -32001,
    /// The job could not start: the medium, the output directory or the
    /// settings. The message says which.
    ScanFailed = -32002,
    /// This engine process is already reading a medium.
    Busy = -32003,
}

/// What the engine tells a client without being asked.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "bindings",
    ts(
        export,
        export_to = "../../argos_ui/ui/src/lib/dto.ts",
        tag = "method",
        content = "params",
        rename_all = "camelCase"
    )
)]
#[serde(tag = "method", content = "params", rename_all = "camelCase")]
pub enum Notification {
    /// A stage began.
    StageBegan(dto::StageBegan),
    /// How far a stage is.
    Progress(dto::Progress),
    /// A stage ended.
    StageDone(dto::StageDone),
    /// How much reached the output directory so far.
    Stored(dto::Stored),
    /// The run changed state.
    State(dto::State),
    /// How much of the medium could not be read so far.
    Unreadable(dto::Unreadable),
    /// Something to know before trusting the result.
    Warning(dto::Warning),
    /// How far a copy is.
    AcquireProgress(dto::AcquireProgress),
    /// A copy ended; this says what reached the image.
    Acquired(dto::Acquired),
    /// A scan ended, and its session directory holds what it found.
    Finished(Box<dto::Summary>),
}

#[cfg(test)]
mod tests {
    use super::{
        Call, Done, ErrorCode, Outcome, Reply, Request, Response, SCHEMA_VERSION, dto, line,
    };

    #[test]
    fn a_scan_request_defaults_to_what_the_command_line_defaults_to() {
        // The UI and `argos scan` must recover the same thing from the same
        // medium. That starts with the two agreeing on what "no options
        // given" means (`A-CLI-FIRST`).
        let request = dto::ScanRequest::default();
        assert!(request.filesystem, "every stage runs by default");
        assert!(request.carving);
        assert!(request.reassembly);
        assert!(request.triage, "triage is on unless asked otherwise");
        assert!(
            !request.previews,
            "previews are derived files and stay opt-in"
        );
    }

    #[test]
    fn a_request_round_trips_through_its_line() {
        let request = Request::new(7, Call::DevicesList);
        let text = line(&request).expect("serialize");
        assert!(text.ends_with('\n'), "a message is exactly one line");
        assert_eq!(text.matches('\n').count(), 1);

        let back: Request = serde_json::from_str(&text).expect("parse");
        assert_eq!(back.id, Some(7));
        assert!(matches!(back.call, Call::DevicesList));
    }

    #[test]
    fn the_method_name_is_the_one_written_in_the_protocol() {
        let text = line(&Request::new(1, Call::ScanPause)).expect("serialize");
        assert!(text.contains(r#""method":"scan.pause""#), "{text}");

        let schema = SCHEMA_VERSION;
        let text = line(&Request::new(2, Call::Handshake { schema })).expect("serialize");
        assert!(text.contains(r#""method":"handshake""#), "{text}");
        assert!(text.contains(&format!(r#""schema":{schema}"#)), "{text}");
    }

    #[test]
    fn an_unknown_method_fails_to_parse_rather_than_being_ignored() {
        // A client one version ahead calling something this engine does not
        // have must get an error, not silence.
        let text = r#"{"jsonrpc":"2.0","id":1,"method":"scan.teleport","params":{}}"#;
        serde_json::from_str::<Request>(text)
            .expect_err("an unknown method must not parse into a call");
    }

    #[test]
    fn a_failure_is_shaped_the_way_json_rpc_specifies() {
        // Asserted against the literal JSON rather than by round-tripping:
        // a wrong shape round-trips perfectly through its own wrongness, and
        // the client that has to read it is not this crate.
        let text = line(&Response::failed(
            Some(4),
            ErrorCode::SchemaMismatch,
            "engine speaks 1",
        ))
        .expect("serialize");
        let json: serde_json::Value = serde_json::from_str(&text).expect("parse");
        assert_eq!(json["jsonrpc"], "2.0");
        assert_eq!(json["id"], 4);
        assert_eq!(json["error"]["code"], ErrorCode::SchemaMismatch as i32);
        assert_eq!(json["error"]["message"], "engine speaks 1");
        assert!(
            json["error"]["error"].is_null(),
            "the failure must not be nested inside itself: {text}"
        );
        assert!(json["result"].is_null(), "a response is one or the other");
    }

    #[test]
    fn a_success_is_shaped_the_way_json_rpc_specifies() {
        let text = line(&Response::ok(
            Some(2),
            Reply::Hello(dto::Hello {
                schema: SCHEMA_VERSION,
                tool_version: "0.1.0".to_owned(),
            }),
        ))
        .expect("serialize");
        let json: serde_json::Value = serde_json::from_str(&text).expect("parse");
        assert_eq!(json["result"]["schema"], SCHEMA_VERSION);
        assert_eq!(json["result"]["toolVersion"], "0.1.0");
        assert!(json["error"].is_null());
    }

    #[test]
    fn a_reply_with_no_value_is_still_an_object() {
        // `untagged` resolves by shape. A unit reply serialized as `null`
        // would be indistinguishable from an absent field, and would then
        // parse as whichever variant happened to accept it first.
        let text = line(&Response::ok(Some(9), Reply::Done(Done::new()))).expect("serialize");
        assert!(text.contains(r#""done":true"#), "{text}");
        let back: Response = serde_json::from_str(&text).expect("parse");
        assert!(matches!(
            back.outcome,
            Outcome::Result(reply) if matches!(*reply, Reply::Done(_))
        ));
    }
}
