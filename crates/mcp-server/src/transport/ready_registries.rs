//! The tool registries an HTTP server has ready.
//!
//! Building a registry describes every tool again, about 12 ms of computing.
//! Every call of the stateless protocol paid that before anything else
//! happened, and so did every call of a connection that asks for a tool
//! surface of its own. What a registry offers depends on a few settings; it
//! holds nothing of the request it was built for, and the server changes none
//! after it is built. So one is kept of each kind that was asked for.

use mcp_tools::ToolRegistry;
use mcp_types::config::{ToolSurfaceProfile, Toolset};
use mcp_types::Config;
use std::sync::{Arc, Mutex, PoisonError};

/// How many kinds are kept. A connection names its kind itself, so there is a
/// limit: the kind that nobody asked for the longest gives way.
const KEPT: usize = 8;

/// What decides which tools a registry offers: every setting that
/// `build_registry` reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Kind {
    toolset: Toolset,
    router_mode: bool,
    consolidated_mode: bool,
    tool_surface_profile: ToolSurfaceProfile,
    capsule_enabled: bool,
    is_http_transport: bool,
}

impl Kind {
    /// `None` for a registry that is built for its request alone: a
    /// progressive one takes up the bundles enabled at that moment, and a
    /// review credential shares nothing with other callers.
    fn of(config: &Config) -> Option<Self> {
        let alone = config.progressive_mode
            || config.is_review_credential_only()
            || config.tool_surface_profile == ToolSurfaceProfile::ReviewCredential;
        (!alone).then_some(Self {
            toolset: config.toolset,
            router_mode: config.router_mode,
            consolidated_mode: config.consolidated_mode,
            tool_surface_profile: config.tool_surface_profile,
            capsule_enabled: config.capsule_enabled,
            is_http_transport: config.is_http_transport,
        })
    }
}

/// One registry of each kind that was asked for, the latest in front.
#[derive(Default)]
pub struct ReadyRegistries(Mutex<Vec<(Kind, Arc<ToolRegistry>)>>);

impl ReadyRegistries {
    /// The registry for these settings: the one that is ready, else a new one.
    pub(super) fn get(
        &self,
        config: &Config,
        build: impl FnOnce() -> ToolRegistry,
    ) -> Arc<ToolRegistry> {
        let Some(kind) = Kind::of(config) else {
            return Arc::new(build());
        };
        if let Some(ready) = self.ready(kind) {
            return ready;
        }
        // Built outside the lock, so that nobody waits for another's kind.
        let built = Arc::new(build());
        if let Some(ready) = self.ready(kind) {
            return ready;
        }
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        kept.insert(0, (kind, built.clone()));
        kept.truncate(KEPT);
        built
    }

    fn ready(&self, kind: Kind) -> Option<Arc<ToolRegistry>> {
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let at = kept.iter().position(|(known, _)| *known == kind)?;
        kept[..=at].rotate_right(1);
        Some(kept[0].1.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn settings() -> Config {
        Config {
            is_http_transport: true,
            ..Config::default()
        }
    }

    /// Asks for a registry; true when one had to be built.
    fn builds(ready: &ReadyRegistries, config: &Config) -> (Arc<ToolRegistry>, bool) {
        let built = Cell::new(false);
        let registry = ready.get(config, || {
            built.set(true);
            ToolRegistry::new(config)
        });
        (registry, built.get())
    }

    #[test]
    fn a_kind_is_built_once_and_each_kind_has_its_own() {
        let ready = ReadyRegistries::default();
        let (first, built) = builds(&ready, &settings());
        assert!(built);
        let (again, built) = builds(&ready, &settings());
        assert!(!built && Arc::ptr_eq(&first, &again));

        let others = [
            Config {
                toolset: Toolset::Light,
                ..settings()
            },
            Config {
                router_mode: !settings().router_mode,
                ..settings()
            },
            Config {
                consolidated_mode: !settings().consolidated_mode,
                ..settings()
            },
            Config {
                tool_surface_profile: ToolSurfaceProfile::OpenaiAgentic,
                ..settings()
            },
            Config {
                capsule_enabled: !settings().capsule_enabled,
                ..settings()
            },
            Config {
                is_http_transport: false,
                ..settings()
            },
        ];
        for other in &others {
            assert!(builds(&ready, other).1, "a kind of its own");
        }
        for known in others.iter().chain([&settings()]) {
            let (registry, built) = builds(&ready, known);
            assert!(!built);
            assert_eq!(registry.tool_surface_profile(), known.tool_surface_profile);
            assert_eq!(registry.is_router_mode(), known.router_mode);
            assert_eq!(registry.is_consolidated_mode(), known.consolidated_mode);
        }
    }

    #[test]
    fn what_a_caller_is_does_not_make_a_kind() {
        let ready = ReadyRegistries::default();
        let ada = Config {
            api_key: Some("ada".to_string()),
            ..settings()
        };
        let ben = Config {
            jwt: Some("ben".to_string()),
            ..settings()
        };
        assert!(builds(&ready, &ada).1);
        assert!(!builds(&ready, &ben).1);
    }

    #[test]
    fn a_progressive_one_and_a_review_credentials_are_never_shared() {
        let ready = ReadyRegistries::default();
        let alone = [
            Config {
                progressive_mode: true,
                ..settings()
            },
            Config {
                capsule_credential: Some("review".to_string()),
                ..settings()
            },
            Config {
                tool_surface_profile: ToolSurfaceProfile::ReviewCredential,
                ..settings()
            },
        ];
        for config in &alone {
            assert!(builds(&ready, config).1 && builds(&ready, config).1);
        }
        assert!(ready.0.lock().unwrap().is_empty());
    }

    #[test]
    fn the_kind_nobody_asked_for_the_longest_gives_way() {
        let ready = ReadyRegistries::default();
        let kinds: Vec<Config> = [
            Toolset::Light,
            Toolset::Standard,
            Toolset::Complete,
            Toolset::Lean,
        ]
        .into_iter()
        .flat_map(|toolset| {
            [false, true].map(|router_mode| Config {
                toolset,
                router_mode,
                ..settings()
            })
        })
        .collect();
        assert_eq!(kinds.len(), KEPT);
        for kind in &kinds {
            assert!(builds(&ready, kind).1);
        }
        // The first one is asked for again, so the second is now the oldest.
        assert!(!builds(&ready, &kinds[0]).1);
        let one_more = Config {
            capsule_enabled: !settings().capsule_enabled,
            ..settings()
        };
        assert!(builds(&ready, &one_more).1);
        assert_eq!(ready.0.lock().unwrap().len(), KEPT);
        assert!(!builds(&ready, &kinds[0]).1);
        assert!(builds(&ready, &kinds[1]).1);
    }

    /// A setting that a registry starts to be built from has to be part of
    /// [`Kind`] too, or one kind would be answered with another's tools. And
    /// a tool that takes the settings as a whole takes along whose they are:
    /// only the local server's own tool may.
    #[test]
    fn a_kind_is_every_setting_that_a_registry_is_built_from() {
        /// The settings that the function starting with `from` reads, and how
        /// often it hands them on whole.
        fn read(source: &str, from: &str, to: &str) -> (Vec<String>, usize) {
            let body = &source[source.find(from).expect(from) + from.len()..];
            let code: Vec<&str> = body[..body.find(to).expect(to)]
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect();
            let mut names = Vec::new();
            let mut whole = 0;
            for rest in code.join("\n").split("config").skip(1) {
                match rest.strip_prefix('.') {
                    Some(name) => names.push(
                        name.chars()
                            .take_while(|c| c.is_alphanumeric() || *c == '_')
                            .collect::<String>(),
                    ),
                    None if rest.starts_with([',', ')', ';', '\n']) => whole += 1,
                    None => {}
                }
            }
            names.sort();
            names.dedup();
            (names, whole)
        }
        let (names, whole) = read(
            include_str!("../server.rs"),
            "pub fn build_registry(",
            "\n}\n",
        );
        assert_eq!(names, ["capsule_enabled", "is_http_transport"]);
        assert_eq!(whole, 2, "the registry itself and the local account tool");
        let (names, whole) = read(
            include_str!("../../../mcp-tools/src/registry.rs"),
            "pub fn new(config: &Config) -> Self {",
            "\n    }\n",
        );
        assert_eq!(
            names,
            [
                "consolidated_mode",
                "progressive_mode",
                "router_mode",
                "tool_surface_profile",
                "toolset"
            ]
        );
        assert_eq!(whole, 0);
    }

    /// The surface profile of a registry can be changed in place, for a local
    /// server's one client. Here that would change it for every caller.
    #[test]
    fn the_http_server_changes_no_registry_after_it_is_built() {
        let server = include_str!("http.rs");
        let tests = server.find("\n#[cfg(test)]\nmod tests {").expect("tests");
        let server = &server[..tests];
        assert!(server.contains("fn ready_registry("));
        for change in [
            "set_tool_surface_profile(",
            "apply_initialize_surface_profile(",
        ] {
            assert!(!server.contains(change), "{change} in http.rs");
        }
    }
}
