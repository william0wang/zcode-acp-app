//! Engines (server ADR-0040) — the Rust port of the mobile client's
//! `src/lib/engines.ts`. The hub delivers the engine catalog — which engines
//! exist, their names and whether each answered its handshake — and this
//! client keeps no list of its own. Every rule about which engine UI shows,
//! and what a session of an engine may do, lives here: no screen carries an
//! engine kind of its own.

use serde_json::Value;

use crate::acp_client::AcpInitializeResult;
use crate::hub::{EngineProbe, EngineProbeStatus};

/// The engine every request means when it names none — and what a hub row
/// without `backendKind` runs.
pub const DEFAULT_ENGINE: &str = "zcode";

pub fn is_default_engine(kind: Option<&str>) -> bool {
    matches!(kind, None | Some(DEFAULT_ENGINE))
}

/// A probe verdict that lets an engine be picked: it answered its handshake,
/// possibly wanting something from the user first. The default engine is never
/// held back — the app's baseline must not hang on a verdict.
pub fn engine_offered(kind: &str, status: EngineProbeStatus) -> bool {
    is_default_engine(Some(kind))
        || matches!(
            status,
            EngineProbeStatus::Ready | EngineProbeStatus::Warning
        )
}

/// The hub's catalog reduced to the engines that may be picked, the default
/// engine first (the catalog's order otherwise).
pub fn offered_engines(engines: &[EngineProbe]) -> Vec<EngineProbe> {
    let mut offered: Vec<EngineProbe> = engines
        .iter()
        .filter(|e| engine_offered(&e.kind, e.probe.status))
        .cloned()
        .collect();
    offered.sort_by_key(|e| !is_default_engine(Some(&e.kind)));
    offered
}

/// What a session's bridge lets this app do with it beyond chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionOps {
    pub fork: bool,
    pub title: bool,
    pub delete: bool,
}

impl SessionOps {
    /// Every entry — what the default engine keeps.
    pub const ALL: SessionOps = SessionOps {
        fork: true,
        title: true,
        delete: true,
    };
    /// Nothing advertised.
    pub const NONE: SessionOps = SessionOps {
        fork: false,
        title: false,
        delete: false,
    };
}

/// Nothing advertised — an instance this app has not attached to. The default
/// engine still keeps its entries (see [`session_ops`]).
impl Default for SessionOps {
    fn default() -> Self {
        SessionOps::NONE
    }
}

/// Which of the session ops an entry may offer. The default engine keeps every
/// entry it always had — its bridge serves rename and delete over HTTP and
/// declares neither. Any other engine gets an entry only when its bridge
/// advertised the matching capability; what an engine does not provide is
/// hidden, never shown failing.
pub fn session_ops(backend_kind: Option<&str>, advertised: SessionOps) -> SessionOps {
    if is_default_engine(backend_kind) {
        SessionOps::ALL
    } else {
        advertised
    }
}

/// The engine a relay announced at `initialize` (`info._meta.engine`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnouncedEngine {
    pub kind: String,
    /// Empty when the bridge announced none — the catalog may still know a name.
    pub label: String,
}

/// What one bridge's `initialize` answer advertised (server ADR-0040): the
/// V2 session capabilities a list row gates its entries on, and the engine
/// the bridge announced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceCaps {
    pub ops: SessionOps,
    /// `None` = the default engine (nothing announced, and no hub row naming
    /// one).
    pub engine: Option<AnnouncedEngine>,
}

impl InstanceCaps {
    /// Nothing advertised: an instance this app has not attached to. The
    /// default engine still keeps its entries (see [`session_ops`]).
    pub const UNKNOWN: InstanceCaps = InstanceCaps {
        ops: SessionOps::NONE,
        engine: None,
    };

    /// The engine's kind as [`is_default_engine`] reads it.
    pub fn kind(&self) -> Option<&str> {
        self.engine.as_ref().map(|e| e.kind.as_str())
    }
}

/// A V2 capability key that the bridge actually declared (present, and not
/// null or false).
fn declared(session: Option<&Value>, key: &str) -> bool {
    match session.and_then(|s| s.get(key)) {
        Some(v) => !v.is_null() && v.as_bool() != Some(false),
        None => false,
    }
}

/// Reads one bridge's `initialize` answer. The engine is the one the bridge
/// announced; a bridge that announced none is read as its discovery row's
/// engine (`row_kind`), and a row that names none is the default engine.
pub fn instance_caps_of(init: &AcpInitializeResult, row_kind: Option<&str>) -> InstanceCaps {
    let session = init.raw.get("capabilities").and_then(|c| c.get("session"));
    let announced = init.raw.pointer("/info/_meta/engine");
    let kind = announced
        .and_then(|e| e.get("kind"))
        .and_then(Value::as_str)
        .or(row_kind)
        .filter(|k| !k.is_empty())
        .map(str::to_string);
    InstanceCaps {
        ops: SessionOps {
            fork: declared(session, "fork"),
            title: declared(session, "title"),
            delete: declared(session, "delete"),
        },
        engine: kind.map(|kind| AnnouncedEngine {
            kind,
            label: announced
                .and_then(|e| e.get("label"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }),
    }
}

/// The display name of an engine: the catalog's label, else what its bridge
/// announced, else `ZCode` for the default engine and the kind itself for any
/// other — never a blank.
pub fn engine_label(
    kind: Option<&str>,
    catalog: &[EngineProbe],
    announced: Option<&AnnouncedEngine>,
) -> String {
    let Some(kind) = kind.filter(|k| !k.is_empty()) else {
        return "ZCode".to_string();
    };
    let from_catalog = catalog
        .iter()
        .find(|e| e.kind == kind)
        .map(|e| e.label.as_str());
    let from_bridge = announced
        .filter(|e| e.kind == kind)
        .map(|e| e.label.as_str());
    if let Some(label) = from_catalog
        .into_iter()
        .chain(from_bridge)
        .find(|l| !l.is_empty())
    {
        return label.to_string();
    }
    if is_default_engine(Some(kind)) {
        "ZCode".to_string()
    } else {
        kind.to_string()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::hub::EngineProbeVerdict;

    fn probe(kind: &str, status: EngineProbeStatus) -> EngineProbe {
        EngineProbe {
            kind: kind.to_string(),
            label: if kind == "antigravity" {
                "Antigravity"
            } else {
                "ZCode"
            }
            .to_string(),
            builtin: kind == "zcode",
            probe: EngineProbeVerdict {
                status,
                version: None,
                message: None,
                checked_at: Some(1),
            },
        }
    }

    fn kinds(engines: &[EngineProbe]) -> Vec<String> {
        offered_engines(engines)
            .into_iter()
            .map(|e| e.kind)
            .collect()
    }

    #[test]
    fn an_engine_is_offered_when_the_hub_lists_it_and_its_verdict_lets_it_be_picked() {
        // The hub's catalog decides what exists: a custom agent, and an engine
        // this release has never heard of, are offered like any other — the
        // client keeps no list of its own. Only an error verdict stays off,
        // and the catalog's order survives behind the default engine.
        assert_eq!(
            kinds(&[
                probe("antigravity", EngineProbeStatus::Error),
                probe("custom:mine", EngineProbeStatus::Ready),
                probe("claude", EngineProbeStatus::Warning),
                probe("zcode", EngineProbeStatus::Ready),
            ]),
            ["zcode", "custom:mine", "claude"]
        );
        // A warning is still pickable, and the default engine leads whatever
        // the catalog's order.
        assert_eq!(
            kinds(&[
                probe("antigravity", EngineProbeStatus::Warning),
                probe("zcode", EngineProbeStatus::Ready)
            ]),
            ["zcode", "antigravity"]
        );
        assert!(offered_engines(&[]).is_empty());
    }

    #[test]
    fn the_default_engine_is_never_held_back_by_a_verdict() {
        assert!(engine_offered("zcode", EngineProbeStatus::Error));
        assert!(!engine_offered("antigravity", EngineProbeStatus::Error));
    }

    #[test]
    fn the_default_engine_keeps_every_entry_and_others_only_what_they_advertised() {
        // The ZCode bridge serves rename and delete over HTTP and declares
        // neither; Antigravity's relay declares none of the three.
        assert_eq!(session_ops(None, SessionOps::NONE), SessionOps::ALL);
        assert_eq!(
            session_ops(Some("zcode"), SessionOps::NONE),
            SessionOps::ALL
        );
        assert_eq!(
            session_ops(Some("antigravity"), SessionOps::NONE),
            SessionOps::NONE
        );
        let mixed = SessionOps {
            fork: true,
            title: false,
            delete: true,
        };
        assert_eq!(session_ops(Some("antigravity"), mixed), mixed);
    }

    #[test]
    fn an_engines_name_comes_from_the_first_source_that_knows_it() {
        let catalog = [probe("antigravity", EngineProbeStatus::Ready)];
        assert_eq!(engine_label(None, &[], None), "ZCode");
        assert_eq!(engine_label(Some("zcode"), &[], None), "ZCode");
        // Nothing knows it: the kind itself, never a blank.
        assert_eq!(engine_label(Some("antigravity"), &[], None), "antigravity");
        // The catalog's label outranks an announced one; an empty label and a
        // source for another engine count for nothing.
        assert_eq!(
            engine_label(Some("antigravity"), &catalog, None),
            "Antigravity"
        );
        let blank = AnnouncedEngine {
            kind: "antigravity".to_string(),
            label: String::new(),
        };
        assert_eq!(
            engine_label(Some("antigravity"), &[], Some(&blank)),
            "antigravity"
        );
        let named = AnnouncedEngine {
            kind: "antigravity".to_string(),
            label: "Antigravity relay".to_string(),
        };
        assert_eq!(
            engine_label(Some("antigravity"), &[], Some(&named)),
            "Antigravity relay"
        );
        let other = AnnouncedEngine {
            kind: "zcode".to_string(),
            label: "ZCode".to_string(),
        };
        assert_eq!(
            engine_label(Some("antigravity"), &[], Some(&other)),
            "antigravity"
        );
    }

    #[test]
    fn a_bridges_initialize_answer_is_read_per_engine() {
        // The ZCode V2 face: fork declared over ACP, rename and delete over
        // HTTP.
        let zcode = AcpInitializeResult {
            raw: json!({ "protocolVersion": 2, "capabilities": { "session": { "fork": {}, "archive": {} } } }),
        };
        assert_eq!(
            instance_caps_of(&zcode, None),
            InstanceCaps {
                ops: SessionOps {
                    fork: true,
                    title: false,
                    delete: false
                },
                engine: None,
            }
        );
        // The hub's row names the engine for a bridge that announced none.
        assert_eq!(
            instance_caps_of(&zcode, Some("antigravity")).engine,
            Some(AnnouncedEngine {
                kind: "antigravity".to_string(),
                label: String::new()
            })
        );
        // A relay announces its agent over whatever its row says, and only
        // what it provides — an explicit false is not a declaration.
        let relay = AcpInitializeResult {
            raw: json!({
                "protocolVersion": 2,
                "capabilities": { "session": { "fork": false, "title": {} } },
                "info": { "_meta": { "engine": { "kind": "antigravity", "label": "Antigravity" } } }
            }),
        };
        assert_eq!(
            instance_caps_of(&relay, Some("zcode")),
            InstanceCaps {
                ops: SessionOps {
                    fork: false,
                    title: true,
                    delete: false
                },
                engine: Some(AnnouncedEngine {
                    kind: "antigravity".to_string(),
                    label: "Antigravity".to_string()
                }),
            }
        );
        assert_eq!(InstanceCaps::UNKNOWN.kind(), None);
    }
}
