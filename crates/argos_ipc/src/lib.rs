#![forbid(unsafe_code)]
#![deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]

use serde::{Deserialize, Serialize};

pub const SCHEMA_VERSION: u32 = 12;

const JSONRPC: &str = "2.0";

pub fn to_line(message: &impl Serialize) -> Result<String, serde_json::Error> {
    let mut text = serde_json::to_string(message)?;
    text.push('\n');
    Ok(text)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Request {
    pub jsonrpc: String,
    pub id: Option<u64>,
    #[serde(flatten)]
    pub call: Call,
}

impl Request {
    #[must_use]
    pub fn new(id: u64, call: Call) -> Self {
        Self {
            jsonrpc: JSONRPC.to_owned(),
            id: Some(id),
            call,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "method", content = "params", rename_all = "camelCase")]
pub enum Call {
    Handshake {
        schema: u32,
    },
    #[serde(rename = "devices.list")]
    DevicesList,
    #[serde(rename = "scan.start")]
    ScanStart(Box<ScanRequest>),
    #[serde(rename = "scan.pause")]
    ScanPause,
    #[serde(rename = "scan.resume")]
    ScanResume,
    #[serde(rename = "scan.cancel")]
    ScanCancel,
    #[serde(rename = "acquire.start")]
    AcquireStart {
        source: String,
        to: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Response {
    pub jsonrpc: String,
    pub id: Option<u64>,
    #[serde(flatten)]
    pub outcome: Outcome,
}

impl Response {
    #[must_use]
    pub fn ok(id: Option<u64>, reply: Reply) -> Self {
        Self {
            jsonrpc: JSONRPC.to_owned(),
            id,
            outcome: Outcome::Result(Box::new(reply)),
        }
    }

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

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum Outcome {
    #[serde(rename = "result")]
    Result(Box<Reply>),
    #[serde(rename = "error")]
    Error(Failure),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Reply {
    Hello(Hello),
    Inventory(Box<Inventory>),
    Started(ScanStarted),
    Acquiring(AcquireStarted),
    Done(Done),
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct Done {
    pub done: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Failure {
    pub code: i32,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum ErrorCode {
    Parse = -32700,
    InvalidRequest = -32600,
    SchemaMismatch = -32000,
    NotReady = -32001,
    ScanFailed = -32002,
    Busy = -32003,
}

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
    StageBegan(StageBegan),
    Progress(Progress),
    StageDone(StageDone),
    Stored(Stored),
    State(State),
    Unreadable(Unreadable),
    Warning(Warning),
    AcquireProgress(AcquireProgress),
    Acquired(Acquired),
    Finished(Box<Summary>),
}

macro_rules! dto {
    ($($(#[$meta:meta])* pub struct $name:ident { $($field:tt)* })*) => {$(
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
        #[cfg_attr(feature = "bindings", derive(ts_rs::TS))]
        #[cfg_attr(
            feature = "bindings",
            ts(export, export_to = "../../argos_ui/ui/src/lib/dto.ts", rename_all = "camelCase")
        )]
        #[serde(rename_all = "camelCase")]
        pub struct $name { $($field)* }
    )*};
}

dto! {
    pub struct Hello {
        pub schema: u32,
        pub tool_version: String,
    }

    pub struct Device {
        pub path: String,
        pub kind: String,
        pub capacity_bytes: Option<u64>,
        pub class: String,
        pub trim: String,
        pub model: Option<String>,
        pub mounts: Vec<String>,
        pub writable_mount: bool,
    }

    pub struct ShadowCopy {
        pub path: String,
        pub index: u32,
    }

    pub struct Inventory {
        pub devices: Vec<Device>,
        pub shadow_copies: Vec<ShadowCopy>,
    }

    pub struct ScanRequest {
        pub source: String,
        pub out: String,
        pub jobs: Option<u32>,
        pub filesystem: bool,
        pub carving: bool,
        pub reassembly: bool,
        pub triage: bool,
        pub min_long_side: Option<u32>,
        pub previews: bool,
        pub reference: Option<String>,
        pub reassembly_budget_seconds: Option<u64>,
    }

    pub struct ScanStarted {
        pub source: String,
        pub out: String,
    }

    pub struct AcquireStarted {
        pub source: String,
        pub to: String,
        pub sectors: u64,
    }

    pub struct AcquireProgress {
        pub pass: String,
        pub done: u64,
        pub total: u64,
    }

    pub struct Acquired {
        pub image: String,
        pub sectors: u64,
        pub recovered: u64,
        pub unreadable_regions: u64,
        pub not_attempted: u64,
        pub stopped_early: bool,
        pub complete: bool,
    }

    pub struct Summary {
        pub state: String,
        pub source: String,
        pub artifacts: u64,
        pub bytes: u64,
        pub omitted: u64,
        pub rejected_candidates: u64,
        pub unreadable_regions: u64,
        pub unreadable_bytes: u64,
        pub session: String,
    }

    pub struct Progress {
        pub stage: String,
        pub unit: String,
        pub done: u64,
        pub total: u64,
    }

    pub struct StageBegan {
        pub stage: String,
        pub unit: String,
        pub total: u64,
    }

    pub struct Stored {
        pub artifacts: u64,
        pub bytes: u64,
    }

    pub struct Unreadable {
        pub regions: u64,
        pub bytes: u64,
    }

    pub struct StageDone {
        pub stage: String,
        pub findings: u64,
    }

    pub struct State {
        pub state: String,
    }

    pub struct Warning {
        pub text: String,
    }
}

impl Default for ScanRequest {
    fn default() -> Self {
        Self {
            source: String::new(),
            out: String::new(),
            jobs: None,
            filesystem: true,
            carving: true,
            reassembly: true,
            triage: true,
            min_long_side: None,
            previews: false,
            reassembly_budget_seconds: None,
            reference: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Call, Done, ErrorCode, Hello, Outcome, Reply, Request, Response, SCHEMA_VERSION,
        ScanRequest, to_line,
    };

    #[test]
    fn a_scan_request_defaults_to_what_the_command_line_defaults_to() {
        let request = ScanRequest::default();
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
        let text = to_line(&request).expect("serialize");
        assert!(text.ends_with('\n'), "a message is exactly one line");
        assert_eq!(text.matches('\n').count(), 1);

        let back: Request = serde_json::from_str(&text).expect("parse");
        assert_eq!(back.id, Some(7));
        assert!(matches!(back.call, Call::DevicesList));
    }

    #[test]
    fn the_method_name_is_the_one_written_in_the_protocol() {
        let text = to_line(&Request::new(1, Call::ScanPause)).expect("serialize");
        assert!(text.contains(r#""method":"scan.pause""#), "{text}");

        let schema = SCHEMA_VERSION;
        let text = to_line(&Request::new(2, Call::Handshake { schema })).expect("serialize");
        assert!(text.contains(r#""method":"handshake""#), "{text}");
        assert!(text.contains(&format!(r#""schema":{schema}"#)), "{text}");
    }

    #[test]
    fn an_unknown_method_fails_to_parse_rather_than_being_ignored() {
        let text = r#"{"jsonrpc":"2.0","id":1,"method":"scan.teleport","params":{}}"#;
        serde_json::from_str::<Request>(text)
            .expect_err("an unknown method must not parse into a call");
    }

    #[test]
    fn a_failure_is_shaped_the_way_json_rpc_specifies() {
        let text = to_line(&Response::failed(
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
        let text = to_line(&Response::ok(
            Some(2),
            Reply::Hello(Hello {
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
        let text =
            to_line(&Response::ok(Some(9), Reply::Done(Done { done: true }))).expect("serialize");
        assert!(text.contains(r#""done":true"#), "{text}");
        let back: Response = serde_json::from_str(&text).expect("parse");
        assert!(matches!(
            back.outcome,
            Outcome::Result(reply) if matches!(*reply, Reply::Done(_))
        ));
    }
}
