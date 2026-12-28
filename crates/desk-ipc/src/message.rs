//! Typed messages exchanged over the service <-> helper pipe.

use crate::info::{AgentInfo, ServiceStart};
use desk_protocol::Message;
use serde::{Deserialize, Serialize};

/// One IPC message. Media and input reuse the wire [`Message`] so frames are never
/// re-encoded between the helper, the service and the viewer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum IpcMessage {
    /// Helper -> service: first message after connecting.
    HelperHello { session_id: u32, pid: u32 },
    /// Carries `ViewerJoin`/`ViewerLeave`/`RequestKeyframe`/`InputEvent` (service -> helper)
    /// and `VideoConfig`/`VideoFrame` (helper -> service).
    Wire(Message),
    /// Helper -> service: the tray user asked for a pairing code.
    PairingCodeRequest,
    /// Service -> helper: the one-time code and its validity in seconds (`0` = refused).
    PairingCode { code: String, ttl_secs: u32 },
    /// Service -> helper: the device IDs of the currently connected viewers.
    Viewers { device_ids: Vec<String> },
    /// Helper -> service: the input desktop is the lock screen / secure desktop (or not).
    DesktopLocked { locked: bool },
    /// Helper -> service: no monitor is attached, nothing can be captured.
    NoDisplay,
    /// Helper -> service: send a fresh [`AgentInfo`] (sent when the tray menu is about to open).
    AgentInfoRequest,
    /// Service -> helper: the agent snapshot for the tray menu (on attach, on change, on request).
    AgentInfo(AgentInfo),
    /// Helper -> service: the tray user asked to drop every viewer now.
    DisconnectAllRequest,
    /// Helper -> service: block (`true`) or allow remote input; resets when the service restarts.
    SetViewOnly { enabled: bool },
    /// Service -> helper: who sends the file offered next (`Wire(FileOffer)` follows).
    FileIncoming {
        transfer_id: String,
        peer_name: String,
    },
    /// Service -> helper: a paired panel connected or offered a file (tray balloon, DAPP-104).
    PeerActivity {
        kind: PeerActivityKind,
        peer_name: String,
        /// File name and size for [`PeerActivityKind::FileOffered`]; empty otherwise.
        detail: String,
    },
    /// Helper -> service: the tray user removed this panel's pairing.
    UnpairRequest { device_id: String },
    /// Helper -> service: the tray user asked to check for an update now (and apply it).
    UpdateRequest,
    /// Service -> helper: what the update check did; `version` is the release concerned
    /// (the installed version when [`UpdateOutcome::UpToDate`]).
    UpdateResult {
        outcome: UpdateOutcome,
        version: String,
    },
    /// Helper -> service: the user changed one value in the Settings window. Only the signed-in
    /// user's verified helper may send it; a remote panel can never reach it.
    ChangeSetting(SettingChange),
    /// Service -> helper: exit cleanly.
    Shutdown,
    /// Service -> helper: how fast to encode for the slowest watching link. `0` = no cap;
    /// `hold` pauses new frames while earlier ones are still on their way.
    VideoRate {
        bitrate_bps: u32,
        fps: u32,
        hold: bool,
    },
    /// Service -> helper: the connection of this resumable transfer is gone; keep what arrived.
    /// For a fetch: stop reading.
    FileSuspended { transfer_id: String },
    /// Service -> helper: `bytes` of a fetched file left for the panel; the helper may read on.
    FileCredit { transfer_id: String, bytes: u32 },
}

/// One value of the Settings window (see [`IpcMessage::ChangeSetting`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum SettingChange {
    /// Name announced to panels; blank is refused, the old name stays.
    DeviceName(String),
    AutoUpdate(bool),
    /// Allow remote access while the screen is locked (nobody at the PC).
    AllowUnattended(bool),
    /// Largest accepted file in MB; outside `1..=1024` is refused.
    MaxUploadMb(u32),
    /// Windows service start type; the service refuses it outside service mode.
    ServiceStart(ServiceStart),
    SharedClipboard(bool),
    /// Whether a paired panel may browse and fetch this PC's files.
    RemoteFiles(bool),
}

/// What an update request led to (see [`IpcMessage::UpdateResult`]).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum UpdateOutcome {
    /// The installed version is the newest.
    UpToDate,
    /// The verified installer was started; the agent restarts in a moment.
    Installing,
    /// A new version is ready but viewers are connected; it installs when they leave.
    Deferred,
    /// The check or the download failed; nothing changed on this PC.
    Failed,
}

/// What a [`IpcMessage::PeerActivity`] reports.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum PeerActivityKind {
    /// A paired panel opened a viewer session.
    Connected,
    /// A paired panel proposed a file.
    FileOffered,
    /// A paired panel fetched a file or folder from this PC.
    FileFetched,
}

impl IpcMessage {
    /// Variant name only. Log this instead of `{:?}`: the full value of a message such as
    /// `PairingCode` is a secret and must never reach a log (DAPP-103 L-03).
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::HelperHello { .. } => "HelperHello",
            Self::Wire(_) => "Wire",
            Self::PairingCodeRequest => "PairingCodeRequest",
            Self::PairingCode { .. } => "PairingCode",
            Self::Viewers { .. } => "Viewers",
            Self::DesktopLocked { .. } => "DesktopLocked",
            Self::NoDisplay => "NoDisplay",
            Self::AgentInfoRequest => "AgentInfoRequest",
            Self::AgentInfo(_) => "AgentInfo",
            Self::DisconnectAllRequest => "DisconnectAllRequest",
            Self::SetViewOnly { .. } => "SetViewOnly",
            Self::FileIncoming { .. } => "FileIncoming",
            Self::PeerActivity { .. } => "PeerActivity",
            Self::UnpairRequest { .. } => "UnpairRequest",
            Self::UpdateRequest => "UpdateRequest",
            Self::UpdateResult { .. } => "UpdateResult",
            Self::ChangeSetting(_) => "ChangeSetting",
            Self::Shutdown => "Shutdown",
            Self::VideoRate { .. } => "VideoRate",
            Self::FileSuspended { .. } => "FileSuspended",
            Self::FileCredit { .. } => "FileCredit",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::info::{PairedPeerInfo, TailnetState};
    use desk_error::DeskResult;
    use desk_protocol::FrameCodec;

    #[test]
    fn roundtrip_through_the_shared_frame_codec() -> DeskResult<()> {
        let messages = vec![
            IpcMessage::HelperHello {
                session_id: 3,
                pid: 99,
            },
            IpcMessage::Wire(Message::VideoFrame {
                ts_us: 5,
                keyframe: true,
                data: vec![1, 2, 3],
            }),
            IpcMessage::PairingCode {
                code: "ABCD-2345".to_string(),
                ttl_secs: 300,
            },
            IpcMessage::Viewers {
                device_ids: vec!["a".to_string()],
            },
            IpcMessage::DesktopLocked { locked: true },
            IpcMessage::AgentInfoRequest,
            IpcMessage::AgentInfo(AgentInfo {
                pc_name: "FARM-01".to_string(),
                local_ip: Some("192.168.1.20".to_string()),
                port: 47800,
                tailnet: TailnetState::Connected,
                tailnet_ips: vec!["100.64.0.7".to_string()],
                device_id: "desk-0123456789abcdef".to_string(),
                fingerprint: "0123-4567".to_string(),
                viewers: 2,
                unavailable: false,
                view_only: true,
                tailnet_auth_url: None,
                takeover_needs_admin: false,
                paired: vec![PairedPeerInfo {
                    device_id: "desk-aaaa".to_string(),
                    name: "Laptop".to_string(),
                }],
                settings: crate::info::AgentSettings {
                    device_name: "Farm PC".to_string(),
                    auto_update: false,
                    allow_unattended: false,
                    max_upload_mb: 50,
                    service_start: ServiceStart::Manual,
                    latest_version: "0.1.3".to_string(),
                    last_update_check: 1_700_000_000,
                    shared_clipboard: false,
                    remote_files: false,
                },
            }),
            IpcMessage::ChangeSetting(SettingChange::DeviceName("Farm PC".to_string())),
            IpcMessage::ChangeSetting(SettingChange::AutoUpdate(false)),
            IpcMessage::ChangeSetting(SettingChange::AllowUnattended(false)),
            IpcMessage::ChangeSetting(SettingChange::MaxUploadMb(50)),
            IpcMessage::ChangeSetting(SettingChange::ServiceStart(ServiceStart::Manual)),
            IpcMessage::PeerActivity {
                kind: PeerActivityKind::FileOffered,
                peer_name: "Laptop".to_string(),
                detail: "a.txt (3 B)".to_string(),
            },
            IpcMessage::UnpairRequest {
                device_id: "desk-aaaa".to_string(),
            },
            IpcMessage::FileIncoming {
                transfer_id: "t1".to_string(),
                peer_name: "Laptop".to_string(),
            },
            IpcMessage::Wire(Message::FileChunk {
                transfer_id: "t1".to_string(),
                offset: 0,
                data: vec![9; 1000],
            }),
            IpcMessage::DisconnectAllRequest,
            IpcMessage::UpdateRequest,
            IpcMessage::UpdateResult {
                outcome: UpdateOutcome::Deferred,
                version: "0.1.1".to_string(),
            },
            IpcMessage::SetViewOnly { enabled: true },
            IpcMessage::Shutdown,
            IpcMessage::FileSuspended {
                transfer_id: "t".to_string(),
            },
            IpcMessage::FileCredit {
                transfer_id: "t".to_string(),
                bytes: 1,
            },
            IpcMessage::VideoRate {
                bitrate_bps: 800_000,
                fps: 15,
                hold: true,
            },
        ];
        for original in messages {
            let frame = FrameCodec::encode_value(&original)?;
            let decoded: Option<(IpcMessage, usize)> = FrameCodec::decode_value(&frame)?;
            assert_eq!(decoded, Some((original, frame.len())));
        }
        Ok(())
    }

    #[test]
    fn an_old_snapshot_without_settings_reads_as_todays_behavior() -> Result<(), serde_json::Error>
    {
        let old = r#"{"pc_name":"A","local_ip":null,"port":1,"tailnet":"Off","tailnet_ips":[],
            "device_id":"d","fingerprint":"f","viewers":0,"unavailable":false,"view_only":false}"#;
        let info: AgentInfo = serde_json::from_str(old)?;
        assert!(info.settings.auto_update && info.settings.allow_unattended);
        assert_eq!(info.settings.service_start, ServiceStart::Automatic);
        Ok(())
    }

    #[test]
    fn kind_never_carries_the_secret() {
        let msg = IpcMessage::PairingCode {
            code: "ABCD-2345".to_string(),
            ttl_secs: 60,
        };
        assert_eq!(msg.kind(), "PairingCode");
        assert!(!msg.kind().contains("2345"));
    }
}
