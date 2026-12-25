//! The plugin host against real plugins built to wasm (`tests/fixtures/
//! plugins`). Session behaviour ported from OpenAC
//! `tests/AcDream.Core.Tests/Plugins/PluginSessionTests.cs` and
//! `PluginLoaderTests.cs`; the WebAssembly specifics (permissions, time limits,
//! memory caps, traps) are this host's own.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ac_plugin::abi::layout::{LAYOUT_SECTION_BYTES, core_shape, import_key, section_at};
use ac_plugin::abi::{
    API_CURRENT, ApiVersion, CharacterInfo, ChatLine, Event, Import, LAYOUT_SECTION, LogLevel, Wire,
};
use ac_plugin::engine::{LAYOUT_REFUSAL, check_layout};
use ac_plugin::fixtures::{fresh_root, install, with_custom_section};
use ac_plugin::{
    HostVersion, PluginEngine, PluginReport, PluginSession, PluginSessionOptions,
    PluginSessionSettings, SessionApi,
};

/// The session side, recorded.
#[derive(Debug, Default)]
struct FakeSession {
    window: bool,
    character: Option<CharacterInfo>,
    logs: Vec<(String, LogLevel, String)>,
    posts: Vec<String>,
    ui: ac_plugin_ui::PluginUi,
    /// Carries out submits at once (as the player speaking them) and
    /// hands the lines it writes back as new chat lines, as the runtime
    /// does; off, submits wait for the session.
    speaks: bool,
    /// Lines written and not yet asked for.
    unheard: Vec<ChatLine>,
    /// How many spells the fake spell table holds.
    spell_table: u32,
    /// How many spells each known-spell list holds.
    known: u32,
    /// The character is in a stay in the world.
    in_world: bool,
    /// The objects placed in the fake world.
    entities: Vec<ac_plugin::abi::world::EntitySnapshot>,
    /// Answers the clock with the computer's (off: the default reply, all
    /// zero, which keeps census lines the same on every run).
    clock: bool,
    /// The lines plugins spoke to objects by id: the object and the text.
    tells: Vec<(u32, String)>,
    /// The spends by ranks plugins sent: the kind, the stat and the cost.
    advanced: Vec<(ac_plugin::abi::character::AdvancementKind, u32, u64)>,
    /// The players plugins asked for a trade, in order.
    trades_asked: Vec<u32>,
    /// The server's open question.
    question: Option<ac_plugin::abi::world::Confirmation>,
}

/// A spell record as long as the retail table's: three strings.
fn fake_spell(spell_id: u32) -> ac_plugin::abi::magic::SpellInfo {
    ac_plugin::abi::magic::SpellInfo {
        spell_id,
        name: format!("Fake Spell Of Testing {spell_id}"),
        description: "Increases the target's ability to test things by a good amount for \n                      a while, as the retail descriptions run on."
            .to_owned(),
        saying: "Zojak Tugeth".to_owned(),
        formula_component_ids: vec![1, 2, 3, 4, 5, 6, 7, 8],
        ..ac_plugin::abi::magic::SpellInfo::default()
    }
}

impl SessionApi for FakeSession {
    fn in_stay(&self) -> bool {
        self.in_world
    }
    fn entities(&self) -> Vec<ac_plugin::abi::world::EntitySnapshot> {
        self.entities.clone()
    }
    fn call(
        &mut self,
        _caller: ac_plugin::Caller<'_>,
        import: Import,
        request: &[u8],
    ) -> Result<Vec<u8>, String> {
        use ac_plugin::abi::{calls, magic::SpellPage, serve};
        let total = self.spell_table;
        match import {
            Import::SpellsPage => serve::<calls::SpellsPage>(request, |(first, count)| SpellPage {
                total,
                spells: (first..total.min(first.saturating_add(count.min(256))))
                    .map(fake_spell)
                    .collect(),
            })
            .map_err(|error| error.to_string()),
            Import::SpellsKnown => {
                serve::<calls::SpellsKnown>(request, |_| (1..=self.known).map(fake_spell).collect())
                    .map_err(|error| error.to_string())
            }
            Import::SpellsKnownIds => {
                serve::<calls::SpellsKnownIds>(request, |_| (1..=self.known).collect())
                    .map_err(|error| error.to_string())
            }
            Import::HostClock if self.clock => serve::<calls::HostClock>(request, |()| {
                let since_epoch = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                ac_plugin::abi::host::Clock {
                    utc_unix_100ns: i64::try_from(since_epoch.as_nanos() / 100).unwrap_or(i64::MAX),
                    ..ac_plugin::abi::host::Clock::default()
                }
            })
            .map_err(|error| error.to_string()),
            // Each landblock asked for, its vertices at the landblock's
            // number in metres.
            Import::LandscapeTerrain => serve::<calls::LandscapeTerrain>(request, |landblocks| {
                landblocks
                    .into_iter()
                    .map(|landblock| ac_plugin::abi::world::LandblockTerrain {
                        landblock,
                        vertices: vec![
                            ac_plugin::abi::world::TerrainVertex {
                                terrain_type: 1,
                                road: 0,
                                height_meters: f32::from(landblock),
                            };
                            81
                        ],
                    })
                    .collect()
            })
            .map_err(|error| error.to_string()),
            Import::LandscapeTerrainPalette => {
                serve::<calls::LandscapeTerrainPalette>(request, |()| {
                    vec![ac_plugin::abi::world::TerrainColor {
                        terrain_type: 1,
                        rgb: 0x5A_5E30,
                        map_rgb: 0x64_9664,
                        name: Some("Grassland".into()),
                    }]
                })
                .map_err(|error| error.to_string())
            }
            // A timed buff and the weaker one an item casts, which never
            // runs out.
            Import::CharacterAllEnchantments => {
                serve::<calls::CharacterAllEnchantments>(request, |()| {
                    use ac_plugin::abi::character::ActiveEnchantment;
                    vec![
                        ActiveEnchantment {
                            spell_id: 0x100,
                            family: 5,
                            tier: 7,
                            seconds_remaining: 3600.0,
                            duration_seconds: 5400.0,
                            caster_id: 0x5000_00C1,
                        },
                        ActiveEnchantment {
                            spell_id: 0x101,
                            family: 5,
                            tier: 5,
                            seconds_remaining: f64::INFINITY,
                            duration_seconds: f64::INFINITY,
                            caster_id: 0x5000_000A,
                        },
                    ]
                })
                .map_err(|error| error.to_string())
            }
            // Sent, as the session sends it, for text not blank once trimmed
            // to any object but 0.
            Import::ChatTellObject => {
                serve::<calls::ChatTellObject>(request, |(object_id, text)| {
                    let sent = object_id != 0 && !text.trim().is_empty();
                    if sent {
                        self.tells.push((object_id, text));
                    }
                    sent
                })
                .map_err(|error| error.to_string())
            }
            // Sent for any id but 0, as the session sends it for a player
            // it knows; 0 is refused.
            // A made-up character: skill 6 trained, a rank of it 1458
            // experience; skill 7 untrained, training it 6 credits; the
            // rest unknown. Sent only by `character_advance_ranks`.
            Import::CharacterAdvancePrice | Import::CharacterAdvanceRanks => {
                use ac_plugin::abi::character::{
                    AdvancementKind as K, RankAdvancementResult, RankAdvancementStatus as S,
                };
                let send = import == Import::CharacterAdvanceRanks;
                serve::<calls::CharacterAdvanceRanks>(request, |r| {
                    let (status, cost, ranks, name) = match (r.kind, r.stat_id) {
                        (K::Skill, 6) if r.ranks == 0 => (S::NoRanks, 0, 0, None),
                        (K::Skill, 6) => (S::Affordable, 1458, 1, Some("Melee Defense")),
                        (K::TrainSkill, 7) => (S::Affordable, 6, 0, Some("Missile Defense")),
                        _ => (S::UnknownStat, 0, 0, None),
                    };
                    let status = if send && status == S::Affordable {
                        self.advanced.push((r.kind, r.stat_id, cost));
                        S::Sent
                    } else {
                        status
                    };
                    RankAdvancementResult {
                        status,
                        cost,
                        ranks,
                        name: name.map(str::to_owned),
                        notice: None,
                    }
                })
                .map_err(|error| error.to_string())
            }
            Import::TradeOpen => serve::<calls::TradeOpen>(request, |partner| {
                use ac_plugin::abi::trade::{TradeResult, TradeStatus};
                if partner == 0 {
                    return TradeResult {
                        status: TradeStatus::Refused,
                        notice: Some("not another player".to_owned()),
                    };
                }
                self.trades_asked.push(partner);
                TradeResult {
                    status: TradeStatus::Sent,
                    notice: None,
                }
            })
            .map_err(|error| error.to_string()),
            Import::DialogOpen => serve::<calls::DialogOpen>(request, |()| self.question.clone())
                .map_err(|error| error.to_string()),
            other => Ok(other.default_reply()),
        }
    }
    fn log(&mut self, plugin_id: &str, level: LogLevel, message: &str) {
        self.logs
            .push((plugin_id.to_owned(), level, message.to_owned()));
    }
    fn window_attached(&self) -> bool {
        self.window
    }
    fn post_chat(&mut self, text: &str, _log_text_type: u32) {
        self.posts.push(text.to_owned());
        if self.speaks {
            self.unheard.push(ChatLine {
                text: text.to_owned(),
                display_text: text.to_owned(),
                ..ChatLine::default()
            });
        }
    }
    fn submit_now(&mut self, submits: &mut Vec<String>) {
        if !self.speaks {
            return;
        }
        for text in std::mem::take(submits) {
            self.unheard.push(ChatLine {
                sender: "Horan".into(),
                display_text: format!("Horan says, \"{text}\""),
                text,
                ..ChatLine::default()
            });
        }
    }
    fn new_chat_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.unheard)
            .into_iter()
            .map(Event::ChatReceived)
            .collect()
    }
    fn character(&self) -> Option<CharacterInfo> {
        self.character.clone()
    }
    fn plugin_ui(&mut self) -> Option<&mut ac_plugin_ui::PluginUi> {
        Some(&mut self.ui)
    }
}

impl FakeSession {
    fn messages(&self, plugin: &str) -> Vec<String> {
        self.logs
            .iter()
            .filter(|(id, _, _)| id == plugin)
            .map(|(_, _, m)| m.clone())
            .collect()
    }
}

fn engine() -> Arc<PluginEngine> {
    Arc::new(PluginEngine::new())
}

/// The deadline of a tick, event, command or callback in the tests of a
/// stuck plugin, so they do not wait the real ten seconds.
const TEST_DEADLINE: std::time::Duration = std::time::Duration::from_secs(1);

/// An engine whose calls are stopped after [`TEST_DEADLINE`].
fn short_engine() -> Arc<PluginEngine> {
    Arc::new(PluginEngine::with_time_limits(ac_plugin::TimeLimits {
        call: TEST_DEADLINE,
        ..ac_plugin::TimeLimits::default()
    }))
}

fn options(roots: &[&Path], allow: Option<&[&str]>) -> PluginSessionOptions {
    PluginSessionOptions {
        roots: roots.iter().map(|r| r.to_path_buf()).collect(),
        allow_list: allow.map(|ids| ids.iter().map(|s| (*s).to_owned()).collect()),
        settings: PluginSessionSettings::empty(),
        host_version: HostVersion::new(0, 1, 0),
        storage: ac_plugin::storage::StorageRoots::default(),
        slow_log: None,
    }
}

fn session(roots: &[&Path], allow: Option<&[&str]>) -> PluginSession {
    PluginSession::new(engine(), options(roots, allow))
}

fn failed(reports: &[PluginReport], id: &str) -> Option<String> {
    reports.iter().find_map(|r| match r {
        PluginReport::Failed { id: failed, error } if failed == id => Some(error.clone()),
        _ => None,
    })
}

fn edit_manifest(folder: &Path, from: &str, to: &str) {
    let path = folder.join("plugin.json");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(from), "{from}");
    std::fs::write(&path, text.replace(from, to)).unwrap();
}

struct Root(PathBuf);

impl Root {
    fn new(tag: &str) -> Self {
        Self(fresh_root(tag))
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// OpenAC `PluginLootClassifierRegistryTests` across two real plugins:
/// `probe` registers `openac.probe/rules`, `hello` asks it through the
/// registry (ignoring case) and gets its verdict; once `probe` unloads, the
/// classifier is gone.
#[test]
fn a_plugin_asks_another_plugins_loot_classifier() {
    let root = Root::new("classifier");
    install(&root.0, "hello");
    install(&root.0, "probe");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], Some(&["openac.hello", "openac.probe"]));
    plugins.start(&mut api);
    assert_eq!(plugins.loaded_ids(), ["openac.hello", "openac.probe"]);
    assert!(plugins.handle_line("/hello classify OPENAC.PROBE/rules", &mut api));
    assert_eq!(
        api.posts.last().unwrap(),
        "hello classify OPENAC.PROBE/rules: Keep by probe"
    );
    assert!(plugins.handle_line("/hello classify openac.probe/other", &mut api));
    assert_eq!(
        api.posts.last().unwrap(),
        "hello classify openac.probe/other: none"
    );
    plugins.request_reload("openac.probe");
    plugins.pump(0.0, None, &mut api);
    plugins.shutdown(&mut api);
    let mut plugins = session(&[&root.0], Some(&["openac.hello"]));
    plugins.start(&mut api);
    assert!(plugins.handle_line("/hello classify openac.probe/rules", &mut api));
    assert_eq!(
        api.posts.last().unwrap(),
        "hello classify openac.probe/rules: none"
    );
    plugins.shutdown(&mut api);
}

/// OpenAC `FilePluginStorage` through a real plugin: a write lands under the
/// plugin's own folder in its character scope (written atomically: no
/// temporary file is left), reads back, lists by key, and the profiles root
/// is refused without its permission.
#[test]
fn a_plugin_stores_text_in_its_own_folder() {
    let root = Root::new("storage-plugins");
    let data = Root::new("storage-data");
    install(&root.0, "hello");
    let mut options = options(&[&root.0], Some(&["openac.hello"]));
    options.storage = ac_plugin::storage::StorageRoots {
        plugin_data: Some(data.0.clone()),
        profiles: Some(data.0.join("vtank")),
    };
    let mut plugins = PluginSession::new(engine(), options);
    let mut api = FakeSession::default();
    plugins.start(&mut api);
    assert!(plugins.handle_line("/hello store kept words", &mut api));
    assert_eq!(
        api.posts.last().unwrap(),
        "hello store: Ok(()) Ok(Some(\"kept words\")) Ok([\"notes/hello.txt\"]) true"
    );
    let folder = data
        .0
        .join("openac.hello")
        .join(ac_host::paths::PLUGIN_FILES_FOLDER_NAME)
        .join("character")
        .join("+Horan");
    assert_eq!(
        std::fs::read_to_string(folder.join("notes").join("hello.txt")).unwrap(),
        "kept words"
    );
    let left: Vec<_> = std::fs::read_dir(folder.join("notes"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["hello.txt"]);
    plugins.shutdown(&mut api);
}

/// Appending and modification times (API 1.16) through a real module (the
/// parity relay, which calls a client function by name): the first append
/// creates the file and its folder, the next adds to its end; the file's
/// modification time is the file system's in Unix milliseconds, none for a
/// file that is not there; the plugin's own files and a key that climbs out
/// are refused, and nothing is written for them.
#[test]
fn a_plugin_appends_to_a_stored_file_and_reads_its_modification_time() {
    use ac_plugin::abi::storage::{StorageKey, StoragePlace, StorageRoot, StorageWrite};
    let root = Root::new("append-plugins");
    let data = Root::new("append-data");
    let package = install(&root.0, "parity");
    let mut options = options(&[&root.0], Some(&["openac.parity"]));
    options.storage = ac_plugin::storage::StorageRoots {
        plugin_data: Some(data.0.clone()),
        profiles: None,
    };
    let mut plugins = PluginSession::new(engine(), options);
    let mut api = FakeSession::default();
    plugins.start(&mut api);
    assert_eq!(plugins.loaded_ids(), ["openac.parity"]);
    let hex = |bytes: &[u8]| -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() };
    let unhex = |text: &str| -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
            .collect()
    };
    let mut seq = 0;
    let mut reply = |import: Import, request: Vec<u8>| -> Vec<u8> {
        seq += 1;
        let line = format!("/parity call {seq} {} {}", import.name(), hex(&request));
        assert!(plugins.handle_line(&line, &mut api));
        let prefix = format!("parity reply {seq} ");
        let messages = api.messages("openac.parity");
        let answer = messages
            .iter()
            .find_map(|m| m.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("no reply {seq}: {messages:?}"));
        unhex(answer)
    };
    let data_place = StoragePlace::global(StorageRoot::PluginData);
    let append = |place: &StoragePlace, key: &str, text: &str| {
        StorageWrite {
            place: place.clone(),
            key: key.into(),
            bytes: text.as_bytes().to_vec(),
        }
        .to_bytes()
    };
    let key = |key: &str| {
        StorageKey {
            place: data_place.clone(),
            key: key.into(),
        }
        .to_bytes()
    };
    let appended = |bytes: Vec<u8>| Result::<(), String>::from_bytes(&bytes).unwrap();
    let modified = |bytes: Vec<u8>| Result::<Option<i64>, String>::from_bytes(&bytes).unwrap();

    assert_eq!(
        modified(reply(Import::StorageModified, key("logs/day.log"))),
        Ok(None)
    );
    for line in ["first line\n", "second \u{e5}\n"] {
        assert_eq!(
            appended(reply(
                Import::StorageAppend,
                append(&data_place, "logs/day.log", line)
            )),
            Ok(())
        );
    }
    let file = data
        .0
        .join("openac.parity")
        .join(ac_host::paths::PLUGIN_FILES_FOLDER_NAME)
        .join("logs")
        .join("day.log");
    assert_eq!(
        std::fs::read(&file).unwrap(),
        "first line\nsecond \u{e5}\n".as_bytes()
    );
    let on_disk = std::fs::metadata(&file)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    assert_eq!(
        modified(reply(Import::StorageModified, key("logs/day.log"))),
        Ok(Some(i64::try_from(on_disk).unwrap()))
    );
    assert_eq!(
        appended(reply(
            Import::StorageAppend,
            append(
                &StoragePlace::global(StorageRoot::PluginFiles),
                "day.log",
                "x"
            )
        )),
        Err("the plugin's own files are read only".to_owned())
    );
    assert!(!package.join("day.log").exists());
    let climbs = "'../day.log' is not a relative storage key".to_owned();
    assert_eq!(
        appended(reply(
            Import::StorageAppend,
            append(&data_place, "../day.log", "x")
        )),
        Err(climbs.clone())
    );
    assert_eq!(
        modified(reply(Import::StorageModified, key("../day.log"))),
        Err(climbs)
    );
    assert!(!data.0.join("openac.parity").join("day.log").exists());
    plugins.shutdown(&mut api);
}

/// Network hosts through a real plugin: a host its manifest lists is
/// reached at once and the reply comes back as its event; another host is
/// refused, the player is asked once, and `/plugin allow` lets it through.
#[test]
fn a_plugin_reaches_listed_hosts_and_the_player_approves_others() {
    use std::io::{Read, Write};
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in server.incoming().take(2) {
            let mut stream = stream.unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() == 1 {
                head.push(byte[0]);
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi")
                .unwrap();
        }
    });
    let root = Root::new("net");
    install(&root.0, "fetcher");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], Some(&["openac.fetcher"]));
    plugins.start(&mut api);
    // Pumps until `text` has been posted `times` times.
    let wait_for =
        |plugins: &mut PluginSession, api: &mut FakeSession, text: &str, times: usize| {
            let count = |api: &FakeSession| api.posts.iter().filter(|p| *p == text).count();
            let start = std::time::Instant::now();
            while count(api) < times && start.elapsed() < std::time::Duration::from_secs(10) {
                plugins.pump(0.0, Some(1), api);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert_eq!(count(api), times, "{:?}", api.posts);
        };
    assert!(plugins.handle_line(&format!("/fetch http://127.0.0.1:{port}/"), &mut api));
    wait_for(&mut plugins, &mut api, "fetched 200 None hi", 1);
    // localhost is not listed: refused, and the player is asked once.
    let other = format!("/fetch http://localhost:{port}/");
    assert!(plugins.handle_line(&other, &mut api));
    assert!(plugins.handle_line(&other, &mut api));
    let asks = api
        .posts
        .iter()
        .filter(|p| p.contains("/plugin allow openac.fetcher localhost"))
        .count();
    assert_eq!(asks, 3, "one ask and two refusals: {:?}", api.posts);
    assert!(plugins.handle_line("/plugin allow openac.fetcher localhost", &mut api));
    assert_eq!(
        api.posts.last().unwrap(),
        "Plugin openac.fetcher may reach localhost this session."
    );
    assert!(plugins.handle_line(&other, &mut api));
    wait_for(&mut plugins, &mut api, "fetched 200 None hi", 2);
    assert_eq!(
        api.posts
            .iter()
            .filter(|p| *p == "fetched 200 None hi")
            .count(),
        2
    );
    plugins.shutdown(&mut api);
}

/// OpenAC `IPluginChat.RegisterInputInterceptor` through a real plugin:
/// before it registers every line passes; then it drops, rewrites or passes
/// each line, and once it unloads its interceptor is gone.
#[test]
fn a_plugin_intercepts_typed_lines() {
    use ac_plugin_abi::callback::InterceptDecision;
    let root = Root::new("intercept");
    install(&root.0, "hello");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], Some(&["openac.hello"]));
    plugins.start(&mut api);
    assert!(!plugins.intercepts_input());
    assert_eq!(
        plugins.intercept("a secret", &mut api),
        InterceptDecision::Pass
    );
    assert!(plugins.handle_line("/hello intercept", &mut api));
    assert_eq!(api.posts.last().unwrap(), "hello intercepts");
    assert!(plugins.intercepts_input());
    assert_eq!(
        plugins.intercept("a secret", &mut api),
        InterceptDecision::Suppress
    );
    assert_eq!(
        plugins.intercept("shout hi there", &mut api),
        InterceptDecision::Rewrite("HI THERE".into())
    );
    assert_eq!(
        plugins.intercept("hello", &mut api),
        InterceptDecision::Pass
    );
    plugins.shutdown(&mut api);
    assert!(!plugins.intercepts_input());
}

#[test]
fn hello_runs_its_verb_chat_tick_and_window_events() {
    let root = Root::new("hello");
    install(&root.0, "hello");
    let mut api = FakeSession {
        character: Some(CharacterInfo {
            id: 0x5000_0001,
            name: "Horan".into(),
            world: "Local".into(),
            ..CharacterInfo::default()
        }),
        ..FakeSession::default()
    };
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    assert_eq!(
        plugins.take_reports(),
        vec![PluginReport::Loaded {
            id: "openac.hello".into()
        }]
    );
    assert_eq!(
        api.messages("openac.hello"),
        vec![
            "hello openac.hello enabled on API 1.21 (client 0.1.0), window attached: false",
            "plugin loaded: openac.hello (Hello)",
        ]
    );

    // A registered verb: the plugin answers at once.
    assert!(plugins.claims_line("/HELLO"));
    assert!(plugins.handle_line("/hello", &mut api));
    assert_eq!(api.posts, vec!["Hello, Horan! (no window is attached)"]);

    // A submit is queued for the session to route after the call.
    assert!(plugins.handle_line("/hello say ping hello everyone", &mut api));
    assert_eq!(plugins.take_submits(), vec!["ping hello everyone"]);

    // 150 ms of session time is ten ticks, and the session counts the
    // rounds it raised.
    assert_eq!(plugins.ticks_raised(), 0);
    plugins.pump(0.150, Some(1), &mut api);
    assert!(plugins.handle_line("/hello ticks", &mut api));
    assert_eq!(api.posts.last().unwrap(), "hello: 10 ticks");
    assert_eq!(plugins.ticks_raised(), 10);

    // Chat comes in as events; the plugin's own posted answer has no
    // speaker, so it does not answer itself.
    plugins.queue_chat(ChatLine {
        sender: "Horan".into(),
        text: "ping hello everyone".into(),
        display_text:
            "<Tell:IIDString:1342177281:Horan>Horan<\\Tell> says, \"ping hello everyone\"".into(),
        ..ChatLine::default()
    });
    plugins.set_window_attached(true);
    api.window = true;
    plugins.pump(0.0, Some(1), &mut api);
    assert_eq!(
        api.posts.last().unwrap(),
        "hello heard #1: <Tell:IIDString:1342177281:Horan>Horan<\\Tell> says, \"ping hello everyone\""
    );
    assert_eq!(
        api.messages("openac.hello").last().unwrap(),
        "hello: window attached: true"
    );
    assert!(plugins.handle_line("/hello", &mut api));
    assert_eq!(
        api.posts.last().unwrap(),
        "Hello, Horan! (a window is attached)"
    );

    plugins.shutdown(&mut api);
    assert_eq!(
        api.messages("openac.hello").last().unwrap(),
        "hello disabled after 10 ticks"
    );
    assert!(plugins.loaded_ids().is_empty());
    assert!(!plugins.claims_line("/hello"));
}

#[test]
fn a_plugin_that_imports_chat_without_the_permission_is_refused_at_load() {
    let root = Root::new("noperm");
    let folder = install(&root.0, "hello");
    edit_manifest(&folder, r#""permissionsVersion": 1,"#, "");
    let text = std::fs::read_to_string(folder.join("plugin.json")).unwrap();
    let start = text.find(r#""permissions""#).unwrap();
    // The list's own closing bracket (a host list inside it has one too).
    let end = text[start..].find("\n  ]").unwrap() + start + 4;
    std::fs::write(
        folder.join("plugin.json"),
        format!("{}\"x\": 0{}", &text[..start], &text[end..]),
    )
    .unwrap();

    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], Some(&["openac.hello"]));
    plugins.start(&mut api);
    let error = failed(&plugins.take_reports(), "openac.hello").unwrap();
    assert!(
        error.contains("imports openac.chat_")
            && error.contains("needs the 'chat' permission plugin.json does not declare"),
        "{error}"
    );
    assert!(plugins.loaded_ids().is_empty());
}

#[test]
fn a_plugin_without_permissions_links_only_basic_imports() {
    let root = Root::new("probe-imports");
    let folder = install(&root.0, "probe");
    let manifest = ac_plugin::PluginManifest::parse(
        &std::fs::read_to_string(folder.join("plugin.json")).unwrap(),
    )
    .unwrap();
    let module = engine().module(&folder.join("probe.wasm")).unwrap();
    let checked = ac_plugin::engine::check_module(&module, &manifest).unwrap();
    assert!(checked.imports.contains(&Import::HostLog));
    assert!(checked.imports.contains(&Import::CharacterInfo));
    // The SDK's chat calls are never linked into a plugin that does not
    // make them.
    assert!(!checked.imports.contains(&Import::ChatSubmit));
    assert!(!checked.imports.contains(&Import::ChatPost));
}

#[test]
fn the_allow_list_picks_and_orders_and_shutdown_runs_in_reverse() {
    let root = Root::new("order");
    install(&root.0, "hello");
    install(&root.0, "probe");

    // Absent: everything, in discovery order (folder names).
    let mut api = FakeSession::default();
    let mut all = session(&[&root.0], None);
    all.start(&mut api);
    assert_eq!(all.loaded_ids(), vec!["openac.hello", "openac.probe"]);
    all.shutdown(&mut api);

    // Empty: nothing at all.
    let mut none = session(&[&root.0], Some(&[]));
    none.start(&mut api);
    assert!(none.loaded_ids().is_empty());
    assert!(none.take_reports().is_empty());

    // Listed: exactly those, in list order (ids match ignoring case).
    let mut api = FakeSession::default();
    let mut listed = session(&[&root.0], Some(&["OPENAC.PROBE", "openac.hello"]));
    listed.start(&mut api);
    assert_eq!(listed.loaded_ids(), vec!["openac.probe", "openac.hello"]);
    listed.shutdown(&mut api);
    let stops: Vec<&str> = api
        .logs
        .iter()
        .map(|(_, _, m)| m.as_str())
        .filter(|m| m.starts_with("hello disabled") || m.starts_with("probe stop"))
        .collect();
    assert_eq!(
        stops,
        vec!["hello disabled after 0 ticks", "probe stop: ticks=0"]
    );
}

#[test]
fn incompatible_plugins_fail_when_listed_and_are_skipped_when_not() {
    let root = Root::new("compat");
    let folder = install(&root.0, "hello");
    edit_manifest(
        &folder,
        r#""minHostVersion": "0.1.0""#,
        r#""minHostVersion": "9.0.0""#,
    );

    let mut api = FakeSession::default();
    let mut unlisted = session(&[&root.0], None);
    unlisted.start(&mut api);
    assert!(unlisted.take_reports().is_empty());

    let mut listed = session(&[&root.0], Some(&["openac.hello"]));
    listed.start(&mut api);
    assert_eq!(
        failed(&listed.take_reports(), "openac.hello").unwrap(),
        "plugin 'openac.hello' requires openAC 9.0.0 or newer (this is 0.1.0)."
    );
}

#[test]
fn a_duplicate_id_across_roots_loads_neither_copy() {
    let first = Root::new("dup-a");
    let second = Root::new("dup-b");
    install(&first.0, "hello");
    install(&second.0, "hello");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&first.0, &second.0], None);
    plugins.start(&mut api);
    let error = failed(&plugins.take_reports(), "openac.hello").unwrap();
    assert!(
        error.starts_with("plugin 'openac.hello' is declared in more than one plugin folder: "),
        "{error}"
    );
    assert!(plugins.loaded_ids().is_empty());
}

#[test]
fn a_listed_plugin_that_is_missing_or_unreadable_is_reported() {
    let root = Root::new("missing");
    let csharp = root.0.join("acdream.old");
    std::fs::create_dir_all(&csharp).unwrap();
    std::fs::write(
        csharp.join("plugin.json"),
        r#"{ "id": "acdream.old", "displayName": "Old", "version": "1.0.0", "entryDll": "Old.dll", "apiVersion": 1 }"#,
    )
    .unwrap();
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], Some(&["openac.nowhere", "acdream.old"]));
    plugins.start(&mut api);
    let reports = plugins.take_reports();
    assert_eq!(
        failed(&reports, "openac.nowhere").unwrap(),
        "plugin 'openac.nowhere' was not found in the configured plugin roots."
    );
    // An unreadable manifest is reported under its folder's name.
    assert!(
        failed(&reports, "acdream.old")
            .unwrap()
            .starts_with("built for OpenAC (C#)")
    );
}

#[test]
fn an_api_version_this_client_does_not_support_is_refused() {
    let root = Root::new("api");
    let folder = install(&root.0, "probe");
    edit_manifest(
        &folder,
        r#""apiVersion": "1.21""#,
        r#""apiVersion": "1.22""#,
    );
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    assert_eq!(
        failed(&plugins.take_reports(), "openac.probe").unwrap(),
        "plugin 'openac.probe' declares apiVersion 1.22, but this build supports 1.0..1.21"
    );
}

/// Hands `hello` a chat line, a status notice and another line, in that
/// order; what it posted.
fn hello_hears_status_between_lines(root: &Path) -> (Vec<String>, Vec<String>) {
    let speech = |text: &str| ChatLine {
        sender: "Horan".into(),
        text: text.into(),
        display_text: text.into(),
        ..ChatLine::default()
    };
    let mut api = FakeSession::default();
    let mut plugins = session(&[root], Some(&["openac.hello"]));
    plugins.start(&mut api);
    plugins.queue_chat(speech("ping hello one"));
    plugins.queue_event(Event::StatusTextReceived(
        "The Corpse of War Armoredillo is already in use by Unkle Leo!".into(),
    ));
    plugins.queue_chat(speech("ping hello two"));
    plugins.pump(0.0, None, &mut api);
    let loaded = plugins.loaded_ids();
    plugins.shutdown(&mut api);
    (api.posts, loaded)
}

/// A status notice reaches a plugin built for API 1.1, in order with the
/// chat lines around it; the same plugin as an API 1.0 SDK built it (its
/// version section and core layout 1.0's) is never sent it, since that
/// SDK would stop the plugin on an event kind it cannot read, and still
/// hears the lines.
#[test]
fn a_status_notice_reaches_only_plugins_built_for_api_1_1() {
    let root = Root::new("status-1-1");
    install(&root.0, "hello");
    let (posts, loaded) = hello_hears_status_between_lines(&root.0);
    assert_eq!(loaded, ["openac.hello"]);
    assert_eq!(
        posts,
        [
            "hello heard #1: ping hello one",
            "hello status: The Corpse of War Armoredillo is already in use by Unkle Leo!",
            "hello heard #2: ping hello two",
        ]
    );

    let root = Root::new("status-1-0");
    let folder = install(&root.0, "hello");
    edit_manifest(&folder, r#""apiVersion": "1.21""#, r#""apiVersion": "1.0""#);
    let wasm = folder.join("hello.wasm");
    let layout = section_at(ApiVersion::new(1, 0));
    let built = std::fs::read(&wasm).unwrap();
    let built = with_custom_section(&built, "openac.api", Some(b"1.0"));
    let built = with_custom_section(&built, LAYOUT_SECTION, Some(&layout));
    std::fs::write(&wasm, built).unwrap();
    let (posts, loaded) = hello_hears_status_between_lines(&root.0);
    assert_eq!(loaded, ["openac.hello"]);
    assert_eq!(
        posts,
        [
            "hello heard #1: ping hello one",
            "hello heard #2: ping hello two",
        ]
    );
}

/// A minimal module importing `openac.<name>` with the convention's shape,
/// carrying the API section, exporting nothing.
fn module_importing(name: &str) -> Vec<u8> {
    fn section(id: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![id, u8::try_from(body.len()).unwrap()];
        out.extend_from_slice(body);
        out
    }
    fn string(text: &str) -> Vec<u8> {
        let mut out = vec![u8::try_from(text.len()).unwrap()];
        out.extend_from_slice(text.as_bytes());
        out
    }
    let mut wasm = b"\0asm\x01\0\0\0".to_vec();
    // One type: (i32, i32) -> i32.
    wasm.extend(section(1, &[1, 0x60, 2, 0x7F, 0x7F, 1, 0x7F]));
    let mut import = vec![1];
    import.extend(string("openac"));
    import.extend(string(name));
    import.extend([0x00, 0x00]);
    wasm.extend(section(2, &import));
    let mut custom = string("openac.api");
    custom.extend_from_slice(b"1.0");
    wasm.extend(section(0, &custom));
    // A layout with no imports: the one import here is not the client's.
    // The core shape is API 1.0's, the version it says it was built for.
    let mut layout = string(LAYOUT_SECTION);
    layout.extend_from_slice(&core_shape(ApiVersion::new(1, 0)).to_le_bytes());
    wasm.extend(section(0, &layout));
    wasm
}

/// The client functions the test plugin `name` imports.
fn imported(name: &str) -> Vec<Import> {
    let path = ac_plugin::fixtures::wasm_directory().join(format!("{name}.wasm"));
    PluginEngine::new()
        .module(&path)
        .unwrap()
        .imports()
        .filter_map(|import| Import::from_name(import.name()))
        .collect()
}

/// This client's layout section, changed by `edit` (given the section and
/// the offset of each import's `(key, shape)` entry).
fn edited_layout(edit: impl FnOnce(&mut Vec<u8>, &dyn Fn(Import) -> usize)) -> Vec<u8> {
    let mut bytes = LAYOUT_SECTION_BYTES.to_vec();
    let entry = |import: Import| {
        let key = import_key(import.name()).to_le_bytes();
        (8..LAYOUT_SECTION_BYTES.len())
            .step_by(16)
            .find(|&at| LAYOUT_SECTION_BYTES[at..at + 8] == key)
            .unwrap()
    };
    edit(&mut bytes, &entry);
    bytes
}

/// The test plugin `name` installed into `root` with its layout section
/// replaced by `layout`, or without one.
fn install_with_layout(root: &Path, name: &str, layout: Option<&[u8]>) {
    let wasm = install(root, name).join(format!("{name}.wasm"));
    let built = std::fs::read(&wasm).unwrap();
    std::fs::write(&wasm, with_custom_section(&built, LAYOUT_SECTION, layout)).unwrap();
}

/// Loads `hello` with `layout` beside an untouched `probe`; hello's failure,
/// if any.
fn load_hello_with_layout(tag: &str, layout: Option<&[u8]>) -> (Option<String>, Vec<String>) {
    let root = Root::new(tag);
    install_with_layout(&root.0, "hello", layout);
    install(&root.0, "probe");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    let error = failed(&plugins.take_reports(), "openac.hello");
    (error, plugins.loaded_ids())
}

#[test]
fn every_test_plugin_is_built_with_this_clients_layout() {
    let engine = PluginEngine::new();
    for name in ["hello", "probe", "misbehave", "uidemo", "fetcher"] {
        let path = ac_plugin::fixtures::wasm_directory().join(format!("{name}.wasm"));
        let module = engine.module(&path).unwrap();
        assert_eq!(check_layout(&module, API_CURRENT), Ok(()), "{name}");
    }
}

/// `probe` as an SDK for API `version` built it, with `layout` as its
/// layout section; whether it loaded, and its failure if not.
fn load_probe_built_for(tag: &str, version: &str, layout: &[u8]) -> (Vec<String>, Option<String>) {
    let root = Root::new(tag);
    let folder = install(&root.0, "probe");
    edit_manifest(
        &folder,
        r#""apiVersion": "1.21""#,
        &format!(r#""apiVersion": "{version}""#),
    );
    let wasm = folder.join("probe.wasm");
    let built = std::fs::read(&wasm).unwrap();
    let built = with_custom_section(&built, "openac.api", Some(version.as_bytes()));
    let built = with_custom_section(&built, LAYOUT_SECTION, Some(layout));
    std::fs::write(&wasm, built).unwrap();
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], Some(&["openac.probe"]));
    plugins.start(&mut api);
    let error = failed(&plugins.take_reports(), "openac.probe");
    let loaded = plugins.loaded_ids();
    plugins.shutdown(&mut api);
    (loaded, error)
}

/// API 1.2 gave the inventory and world-object records a field (a house
/// hook's item types). A plugin an API 1.1 SDK built, which reads those
/// records (`probe` imports `items_owned` and `world_objects`), still
/// loads: its layout is compared with the shapes API 1.1 had, and the
/// session sends it the records as they were then. The same plugin
/// claiming 1.1 with this SDK's shapes is refused.
#[test]
fn a_plugin_built_for_api_1_1_loads_with_the_records_it_knew() {
    let used = imported("probe");
    assert!(used.contains(&Import::ItemsOwned) && used.contains(&Import::WorldObjects));
    let v1_1 = ApiVersion::new(1, 1);
    let (loaded, error) = load_probe_built_for("probe-1-1", "1.1", &section_at(v1_1));
    assert_eq!((loaded, error), (vec!["openac.probe".to_owned()], None));

    let (loaded, error) = load_probe_built_for("probe-1-1-new", "1.1", &LAYOUT_SECTION_BYTES);
    assert!(loaded.is_empty());
    assert!(error.unwrap().contains(LAYOUT_REFUSAL));
}

/// API 1.3 added the world-triangle and marker imports and nothing else: `probe` as
/// an API 1.2 SDK built it still loads.
#[test]
fn a_plugin_built_for_api_1_2_still_loads() {
    let v1_2 = ApiVersion::new(1, 2);
    let (loaded, error) = load_probe_built_for("probe-1-2", "1.2", &section_at(v1_2));
    assert_eq!((loaded, error), (vec!["openac.probe".to_owned()], None));
}

/// API 1.4 gave the theme's kind more variants: `probe` as an API 1.3 SDK
/// built it still loads.
#[test]
fn a_plugin_built_for_api_1_3_still_loads() {
    let v1_3 = ApiVersion::new(1, 3);
    let (loaded, error) = load_probe_built_for("probe-1-3", "1.3", &section_at(v1_3));
    assert_eq!((loaded, error), (vec!["openac.probe".to_owned()], None));
}

/// API 1.5 gave a path preview's plan two fields at its end: `probe` as an
/// API 1.4 SDK built it still loads.
#[test]
fn a_plugin_built_for_api_1_4_still_loads() {
    let v1_4 = ApiVersion::new(1, 4);
    let (loaded, error) = load_probe_built_for("probe-1-4", "1.4", &section_at(v1_4));
    assert_eq!((loaded, error), (vec!["openac.probe".to_owned()], None));
}

/// API 1.6 added only pointer kinds (hover, leave), no shape, and API 1.7
/// the server's last position at the end of the world-object records:
/// `probe` as an API 1.5 SDK built it still loads.
#[test]
fn a_plugin_built_for_api_1_5_still_loads() {
    let v1_5 = ApiVersion::new(1, 5);
    let (loaded, error) = load_probe_built_for("probe-1-5", "1.5", &section_at(v1_5));
    assert_eq!((loaded, error), (vec!["openac.probe".to_owned()], None));
}

/// API 1.7 gave the world-object and hostile-target records the server's
/// last position at their end, and added plugin services: `probe` (which
/// reads world objects) as an API 1.6 SDK built it still loads.
#[test]
fn a_plugin_built_for_api_1_6_still_loads() {
    let v1_6 = ApiVersion::new(1, 6);
    let (loaded, error) = load_probe_built_for("probe-1-6", "1.6", &section_at(v1_6));
    assert_eq!((loaded, error), (vec!["openac.probe".to_owned()], None));
}

/// API 1.8 added the status board's change notices (an event and two
/// imports, each marked `since`): `probe` as an API 1.7 SDK built it still
/// loads.
#[test]
fn a_plugin_built_for_api_1_7_still_loads() {
    let v1_7 = ApiVersion::new(1, 7);
    let (loaded, error) = load_probe_built_for("probe-1-7", "1.7", &section_at(v1_7));
    assert_eq!((loaded, error), (vec!["openac.probe".to_owned()], None));
}

/// API 1.10 added only an import (every enchantment on the character):
/// `probe` as an API 1.9 SDK built it still loads.
#[test]
fn a_plugin_built_for_api_1_9_still_loads() {
    let v1_9 = ApiVersion::new(1, 9);
    let (loaded, error) = load_probe_built_for("probe-1-9", "1.9", &section_at(v1_9));
    assert_eq!((loaded, error), (vec!["openac.probe".to_owned()], None));
}

/// API 1.11 gave the selection event a source (marked `since`): `probe` as
/// an API 1.10 SDK built it still loads.
#[test]
fn a_plugin_built_for_api_1_10_still_loads() {
    let v1_10 = ApiVersion::new(1, 10);
    let (loaded, error) = load_probe_built_for("probe-1-10", "1.10", &section_at(v1_10));
    assert_eq!((loaded, error), (vec!["openac.probe".to_owned()], None));
}

/// API 1.12 gave the projectile path query a launch speed and the canvas
/// registration `in_markup` (both marked `since`), and added an import and
/// an event: `probe` (which asks projectile paths) as an API 1.11 SDK built
/// it still loads.
#[test]
fn a_plugin_built_for_api_1_11_still_loads() {
    let v1_11 = ApiVersion::new(1, 11);
    let (loaded, error) = load_probe_built_for("probe-1-11", "1.11", &section_at(v1_11));
    assert_eq!((loaded, error), (vec!["openac.probe".to_owned()], None));
}

/// API 1.15 added only an import (a tell to an object by its id): `probe`
/// as an API 1.14 SDK built it still loads.
#[test]
fn a_plugin_built_for_api_1_14_still_loads() {
    let v1_14 = ApiVersion::new(1, 14);
    let (loaded, error) = load_probe_built_for("probe-1-14", "1.14", &section_at(v1_14));
    assert_eq!((loaded, error), (vec!["openac.probe".to_owned()], None));
}

/// API 1.16 added imports, trade event kinds and record fields, each
/// marked `since`: `probe` as an API 1.15 SDK built it still loads.
#[test]
fn a_plugin_built_for_api_1_15_still_loads() {
    let v1_15 = ApiVersion::new(1, 15);
    let (loaded, error) = load_probe_built_for("probe-1-15", "1.15", &section_at(v1_15));
    assert_eq!((loaded, error), (vec!["openac.probe".to_owned()], None));
}

/// API 1.17 added only a field at the end of the world-object record
/// (marked `since`): `probe` as an API 1.16 SDK built it still loads.
#[test]
fn a_plugin_built_for_api_1_16_still_loads() {
    let v1_16 = ApiVersion::new(1, 16);
    let (loaded, error) = load_probe_built_for("probe-1-16", "1.16", &section_at(v1_16));
    assert_eq!((loaded, error), (vec!["openac.probe".to_owned()], None));
}

/// API 1.18 added imports (a spend priced by ranks) and fields at the end of
/// the walk report (marked `since`): `probe` as an API 1.17 SDK built it
/// still loads.
#[test]
fn a_plugin_built_for_api_1_17_still_loads() {
    let v1_17 = ApiVersion::new(1, 17);
    let (loaded, error) = load_probe_built_for("probe-1-17", "1.17", &section_at(v1_17));
    assert_eq!((loaded, error), (vec!["openac.probe".to_owned()], None));
}

/// API 1.19 added only a field at the end of the record of an ended
/// inventory request (marked `since`): `probe` as an API 1.18 SDK built it
/// still loads.
#[test]
fn a_plugin_built_for_api_1_18_still_loads() {
    let v1_18 = ApiVersion::new(1, 18);
    let (loaded, error) = load_probe_built_for("probe-1-18", "1.18", &section_at(v1_18));
    assert_eq!((loaded, error), (vec!["openac.probe".to_owned()], None));
}

/// API 1.20 added only an attribute to the window markup: `probe` as an API
/// 1.19 SDK built it still loads.
#[test]
fn a_plugin_built_for_api_1_19_still_loads() {
    let v1_19 = ApiVersion::new(1, 19);
    let (loaded, error) = load_probe_built_for("probe-1-19", "1.19", &section_at(v1_19));
    assert_eq!((loaded, error), (vec!["openac.probe".to_owned()], None));
}

/// API 1.21 added only an attribute to the window markup: `probe` as an API
/// 1.20 SDK built it still loads.
#[test]
fn a_plugin_built_for_api_1_20_still_loads() {
    let v1_20 = ApiVersion::new(1, 20);
    let (loaded, error) = load_probe_built_for("probe-1-20", "1.20", &section_at(v1_20));
    assert_eq!((loaded, error), (vec!["openac.probe".to_owned()], None));
}

/// API 1.18: a plugin prices a spend by ranks and sends it through a real
/// module; the session hears what was sent, the plugin the price.
#[test]
fn a_plugin_prices_and_sends_a_spend_by_ranks() {
    use ac_plugin::abi::character::AdvancementKind as K;
    let (_root, mut plugins, mut api) = suite_session("advance-ranks", engine(), &["suite"]);
    assert_eq!(plugins.loaded_ids(), ["openac.suite"]);
    let (p, a) = (&mut plugins, &mut api);
    assert_eq!(
        order(p, a, "suite", "price skill 6 1"),
        "suite price 6: Affordable 1458 1 Melee Defense"
    );
    assert_eq!(
        order(p, a, "suite", "raise skill 6 0"),
        "suite raise 6: NoRanks 0 0 -"
    );
    assert_eq!(
        order(p, a, "suite", "raise train 7 0"),
        "suite raise 7: Sent 6 0 Missile Defense"
    );
    assert_eq!(
        order(p, a, "suite", "raise vital 4 1"),
        "suite raise 4: UnknownStat 0 0 -"
    );
    assert_eq!(api.advanced, [(K::TrainSkill, 7, 6)]);
}

/// API 1.16: a plugin asks another player for a trade and reads the
/// server's open question through a real module; the session hears whom
/// it asked, and the plugin hears the answers.
#[test]
fn a_plugin_asks_for_a_trade_and_reads_the_open_question() {
    let (_root, mut plugins, mut api) = suite_session("trade-open", engine(), &["suite"]);
    assert_eq!(plugins.loaded_ids(), ["openac.suite"]);
    let (p, a) = (&mut plugins, &mut api);
    assert_eq!(
        order(p, a, "suite", "trade open 1342177282"),
        "suite trade open 1342177282: Sent -"
    );
    assert_eq!(
        order(p, a, "suite", "trade open 0"),
        "suite trade open 0: Refused not another player"
    );
    assert_eq!(api.trades_asked, [0x5000_0002]);
    let (p, a) = (&mut plugins, &mut api);
    assert_eq!(order(p, a, "suite", "dialog"), "suite dialog: none");
    api.question = Some(ac_plugin::abi::world::Confirmation {
        context_id: 7,
        kind: 5,
        text: "You determine that you have a 33 percent chance to succeed.".to_owned(),
    });
    assert_eq!(
        order(&mut plugins, &mut api, "suite", "dialog"),
        "suite dialog: 7 5 You determine that you have a 33 percent chance to succeed."
    );
}

/// API 1.16: an enchantment's whole duration and caster reach a plugin
/// through a real module (infinite for one that does not run out).
#[test]
fn a_plugin_reads_an_enchantments_whole_duration_and_caster() {
    let (_root, mut plugins, mut api) = suite_session("durations", engine(), &["suite"]);
    assert_eq!(
        order(&mut plugins, &mut api, "suite", "durations"),
        "suite durations: 0x100 5400 0x500000c1, 0x101 inf 0x5000000a"
    );
}

/// The trade events API 1.16 added reach a plugin built for it through a
/// real module, in order with the kinds API 1.0 had; `rawbytes` as an API
/// 1.15 SDK built it is never handed one (its SDK would stop the plugin
/// on a kind it cannot read) and still gets the older kinds, byte for byte.
#[test]
fn a_new_trade_event_kind_reaches_only_plugins_built_for_api_1_16() {
    use ac_plugin::abi::trade::TradeEvent;
    let events = [
        Event::Trade(TradeEvent::Opened((0x5000_000A, 0x5000_0002))),
        Event::Trade(TradeEvent::ItemAdded((0x8000_0001, true))),
        Event::Trade(TradeEvent::ItemRemoved((0x8000_0001, true))),
        Event::Trade(TradeEvent::AcceptanceWithdrawn(0x5000_0002)),
        Event::Trade(TradeEvent::PartnerAccepted(0x5000_0002)),
        Event::Trade(TradeEvent::OwnAccepted(0x5000_000A)),
        Event::Trade(TradeEvent::AcceptancesCleared),
        Event::Trade(TradeEvent::ItemRefused((0x8000_0001, 0x0426))),
        Event::Trade(TradeEvent::Completed),
        Event::Trade(TradeEvent::Reset(0x5000_000A)),
        Event::Trade(TradeEvent::CloseReason(0x51)),
        Event::Trade(TradeEvent::Closed),
    ];
    let old = |event: &Event| {
        matches!(
            event,
            Event::Trade(
                TradeEvent::Opened(_)
                    | TradeEvent::ItemAdded(_)
                    | TradeEvent::PartnerAccepted(_)
                    | TradeEvent::Closed
            )
        )
    };
    for version in [ApiVersion::new(1, 15), API_CURRENT] {
        let root = Root::new(&format!("raw-trade-{version}"));
        install_built_for(&root.0, "rawbytes", version);
        let mut api = FakeSession::default();
        let mut plugins = session(&[&root.0], Some(&["openac.rawbytes"]));
        plugins.start(&mut api);
        assert_eq!(plugins.loaded_ids(), ["openac.rawbytes"], "{version}");
        for event in &events {
            plugins.queue_event(event.clone());
        }
        plugins.pump(0.0, None, &mut api);
        let loaded = plugins.loaded_ids();
        plugins.shutdown(&mut api);
        assert_eq!(loaded, ["openac.rawbytes"], "{version}: still running");
        let expected: Vec<Vec<u8>> = events
            .iter()
            .filter(|event| version == API_CURRENT || old(event))
            .map(|event| event.to_bytes_at(version))
            .collect();
        assert_eq!(raw_handed(&api, "event"), expected, "{version}");
    }
    // The suite decodes each kind as the client sent it.
    let (_root, mut plugins, mut api) = suite_session("trade-events", engine(), &["suite"]);
    for event in &events {
        plugins.queue_event(event.clone());
    }
    plugins.pump(0.0, None, &mut api);
    let heard: Vec<String> = api
        .messages("openac.suite")
        .into_iter()
        .filter(|m| m.starts_with("suite heard trade "))
        .collect();
    let expected: Vec<String> = events
        .iter()
        .map(|event| match event {
            Event::Trade(trade) => format!("suite heard trade {trade:?}"),
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(heard, expected);
}

/// API 1.15: a plugin speaks to an object by its id through a real module;
/// the session hears the object and the text as the plugin gave them, and
/// the plugin hears whether it was sent (not for no text, nor object 0).
#[test]
fn a_plugin_speaks_to_an_object_by_its_id() {
    let (_root, mut plugins, mut api) = suite_session("tell-object", engine(), &["suite"]);
    assert_eq!(plugins.loaded_ids(), ["openac.suite"]);
    let (p, a) = (&mut plugins, &mut api);
    assert_eq!(
        order(p, a, "suite", "tell 2147553572 level 3"),
        "suite tell 2147553572: true"
    );
    assert_eq!(
        order(p, a, "suite", "tell 2147553572"),
        "suite tell 2147553572: false"
    );
    assert_eq!(
        order(p, a, "suite", "tell 0 level 3"),
        "suite tell 0: false"
    );
    assert_eq!(api.tells, [(0x8001_1124, "level 3".to_owned())]);
}

/// API 1.10: a plugin reads every enchantment on the character through a
/// real module, the ones a stronger enchantment surpasses and the ones that
/// never run out among them, apart from those in effect.
#[test]
fn a_plugin_reads_every_enchantment_on_the_character() {
    let (_root, mut plugins, mut api) = suite_session("all-enchantments", engine(), &["suite"]);
    assert_eq!(plugins.loaded_ids(), ["openac.suite"]);
    assert_eq!(
        order(&mut plugins, &mut api, "suite", "enchantments"),
        "suite enchantments: 2 on, 0 in effect, 1 without end"
    );
}

/// An object change reaches a plugin exactly as its API version encodes
/// it, through a real module: `rawbytes` built for API 1.5 or 1.6 is
/// handed the world object without the server's last position (byte for
/// byte that version's encoding); built for this API it gets it.
#[test]
fn a_world_objects_server_position_reaches_only_plugins_built_for_api_1_7() {
    use ac_plugin::abi::world::{ObjectChange, Position, WorldObject};
    let server = Position::from_cell(0x0032_01D9, [87.35, -10.2, 18.01], 90.0);
    let event = Event::ObjectChanged(ObjectChange {
        object_id: 0x8012_D57D,
        revision: 4,
        current: Some(WorldObject {
            object_id: 0x8012_D57D,
            name: "Drift-Touched Tusker Bull".into(),
            position: Some(Position::from_cell(0x0032_01DE, [92.7, -19.0, 18.0], 0.0)),
            server_position: Some(server.clone()),
            ..WorldObject::default()
        }),
        ..ObjectChange::default()
    });
    for version in [ApiVersion::new(1, 5), ApiVersion::new(1, 6), API_CURRENT] {
        let root = Root::new(&format!("raw-server-position-{version}"));
        install_built_for(&root.0, "rawbytes", version);
        let mut api = FakeSession::default();
        let mut plugins = session(&[&root.0], Some(&["openac.rawbytes"]));
        plugins.start(&mut api);
        assert_eq!(plugins.loaded_ids(), ["openac.rawbytes"], "{version}");
        plugins.queue_event(event.clone());
        plugins.pump(0.0, None, &mut api);
        plugins.shutdown(&mut api);
        let handed = raw_handed(&api, "event");
        assert_eq!(handed, [event.to_bytes_at(version)], "{version}");
        let Ok(Event::ObjectChanged(read)) = Event::from_bytes_at(&handed[0], version) else {
            panic!("{version}: an object change");
        };
        let read = read.current.unwrap();
        assert_eq!(read.name, "Drift-Touched Tusker Bull", "{version}");
        if version == API_CURRENT {
            assert_eq!(handed[0], event.to_bytes());
            assert_eq!(read.server_position, Some(server.clone()));
        } else {
            assert!(handed[0].len() < event.to_bytes().len(), "{version}");
            assert_eq!(read.server_position, None, "{version}");
        }
    }
}

/// A selection change reaches a plugin exactly as its API version encodes
/// it, through a real module: `rawbytes` built for API 1.10 is handed the
/// change without who made it (byte for byte the 1.10 encoding) and reads
/// it as the client's own; built for this API it gets it.
#[test]
fn the_selection_source_reaches_only_plugins_built_for_api_1_11() {
    use ac_plugin::abi::world::{SelectionChange, selection_source};
    let event = Event::SelectionChanged(SelectionChange {
        previous: None,
        selected: Some(0x8012_D57D),
        source: selection_source::MOUSE,
    });
    for version in [ApiVersion::new(1, 10), API_CURRENT] {
        let root = Root::new(&format!("raw-selection-{version}"));
        install_built_for(&root.0, "rawbytes", version);
        let mut api = FakeSession::default();
        let mut plugins = session(&[&root.0], Some(&["openac.rawbytes"]));
        plugins.start(&mut api);
        assert_eq!(plugins.loaded_ids(), ["openac.rawbytes"], "{version}");
        plugins.queue_event(event.clone());
        plugins.pump(0.0, None, &mut api);
        plugins.shutdown(&mut api);
        let handed = raw_handed(&api, "event");
        assert_eq!(handed, [event.to_bytes_at(version)], "{version}");
        let Ok(Event::SelectionChanged(read)) = Event::from_bytes_at(&handed[0], version) else {
            panic!("{version}: a selection change");
        };
        assert_eq!(read.selected, Some(0x8012_D57D), "{version}");
        if version == API_CURRENT {
            assert_eq!(handed[0], event.to_bytes());
            assert_eq!(read.source, selection_source::MOUSE);
        } else {
            assert_eq!(handed[0].len() + 1, event.to_bytes().len(), "{version}");
            assert_eq!(read.source, selection_source::SYSTEM, "{version}");
        }
    }
}

/// A path preview's plan reaches a plugin exactly as its API version
/// encodes it, through a real module: `rawbytes` built for API 1.4 is
/// handed the plan without the grid it reused or the worker's time (byte
/// for byte the 1.4 encoding); built for this API it gets both.
#[test]
fn a_navigation_plan_reaches_each_plugin_in_its_api_versions_encoding() {
    use ac_plugin::abi::navigation::{NavigationPlan, NavigationPlanStatus};
    let event = Event::NavigationPlan(NavigationPlan {
        handle: 7,
        status: NavigationPlanStatus::Routed,
        reason: "routed".into(),
        length_meters: 12.5,
        grid_reused: true,
        took_ms: 3.25,
        ..NavigationPlan::default()
    });
    for version in [ApiVersion::new(1, 4), API_CURRENT] {
        let root = Root::new(&format!("raw-plan-{version}"));
        install_built_for(&root.0, "rawbytes", version);
        let mut api = FakeSession::default();
        let mut plugins = session(&[&root.0], Some(&["openac.rawbytes"]));
        plugins.start(&mut api);
        assert_eq!(plugins.loaded_ids(), ["openac.rawbytes"], "{version}");
        plugins.queue_event(event.clone());
        plugins.pump(0.0, None, &mut api);
        plugins.shutdown(&mut api);
        let handed = raw_handed(&api, "event");
        assert_eq!(handed, [event.to_bytes_at(version)], "{version}");
        let Ok(Event::NavigationPlan(read)) = Event::from_bytes_at(&handed[0], version) else {
            panic!("{version}: a plan");
        };
        assert_eq!(read.length_meters, 12.5, "{version}");
        if version == API_CURRENT {
            assert_eq!(handed[0], event.to_bytes());
            assert!(read.grid_reused);
            assert_eq!(read.took_ms, 3.25);
        } else {
            assert_eq!(handed[0].len() + 5, event.to_bytes().len(), "{version}");
            assert!(!read.grid_reused);
            assert_eq!(read.took_ms, 0.0);
        }
    }
}

/// A reach search's answer reaches a plugin built for API 1.5, through a
/// real module, byte for byte as this API encodes it; the same plugin as an
/// API 1.4 SDK built it is never sent it, since that SDK would stop the
/// plugin on an event kind it cannot read.
#[test]
fn a_reach_answer_reaches_only_plugins_built_for_api_1_5() {
    use ac_plugin::abi::navigation::{CellReach, NavigationPlanStatus, NavigationReach};
    let event = Event::NavigationReach(NavigationReach {
        handle: 3,
        status: NavigationPlanStatus::Routed,
        cells: vec![CellReach {
            cell_id: 0x0032_0100,
            route_meters: 4.5,
            by_drop: true,
            ..CellReach::default()
        }],
        reason: "1 cells reached".into(),
        grid_reused: true,
        took_ms: 9.0,
    });
    for version in [ApiVersion::new(1, 4), API_CURRENT] {
        let root = Root::new(&format!("raw-reach-{version}"));
        install_built_for(&root.0, "rawbytes", version);
        let mut api = FakeSession::default();
        let mut plugins = session(&[&root.0], Some(&["openac.rawbytes"]));
        plugins.start(&mut api);
        assert_eq!(plugins.loaded_ids(), ["openac.rawbytes"], "{version}");
        plugins.queue_event(event.clone());
        plugins.pump(0.0, None, &mut api);
        plugins.shutdown(&mut api);
        let handed = raw_handed(&api, "event");
        if version == API_CURRENT {
            assert_eq!(handed, [event.to_bytes()]);
        } else {
            assert!(handed.is_empty(), "{version}: {handed:?}");
        }
    }
}

/// Installs the test plugin `name` into `root` as an SDK for API `version`
/// built it: its manifest, version section and layout section that
/// version's ([`section_at`]). This SDK's own version installs it as built.
fn install_built_for(root: &Path, name: &str, version: ApiVersion) -> PathBuf {
    let folder = install(root, name);
    if version == API_CURRENT {
        return folder;
    }
    edit_manifest(
        &folder,
        &format!(r#""apiVersion": "{API_CURRENT}""#),
        &format!(r#""apiVersion": "{version}""#),
    );
    let wasm = folder.join(format!("{name}.wasm"));
    let built = std::fs::read(&wasm).unwrap();
    let built = with_custom_section(&built, "openac.api", Some(version.to_string().as_bytes()));
    let built = with_custom_section(&built, LAYOUT_SECTION, Some(&section_at(version)));
    std::fs::write(&wasm, built).unwrap();
    folder
}

/// The bytes `rawbytes` logged for its `kind` (`event` or `callback`)
/// handings, in order, exactly as the client handed them to it.
fn raw_handed(api: &FakeSession, kind: &str) -> Vec<Vec<u8>> {
    let prefix = format!("{kind} ");
    api.logs
        .iter()
        .filter(|(id, _, _)| id == "openac.rawbytes")
        .filter_map(|(_, _, line)| line.strip_prefix(&prefix))
        .map(|hex| {
            (0..hex.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
                .collect()
        })
        .collect()
}

/// An object change, its world object a house hook with item-type bits
/// (a field API 1.2 added).
fn hook_object_changed() -> Event {
    use ac_plugin::abi::world::{ObjectChange, WorldObject};
    Event::ObjectChanged(ObjectChange {
        object_id: 0x7000_0001,
        revision: 3,
        current: Some(WorldObject {
            object_id: 0x7000_0001,
            name: "Wall Hook".into(),
            hook_item_types: 0x0000_0080,
            ..WorldObject::default()
        }),
        ..ObjectChange::default()
    })
}

/// An object change reaches a plugin exactly as its API version encodes
/// it: a plugin built for API 1.1 gets the world object without the house
/// hook's item types (byte for byte the 1.1 encoding), one built for 1.2
/// gets the field.
#[test]
fn an_object_change_reaches_each_plugin_in_its_api_versions_encoding() {
    let event = hook_object_changed();
    for version in [ApiVersion::new(1, 1), API_CURRENT] {
        let root = Root::new(&format!("raw-event-{version}"));
        install_built_for(&root.0, "rawbytes", version);
        let mut api = FakeSession::default();
        let mut plugins = session(&[&root.0], Some(&["openac.rawbytes"]));
        plugins.start(&mut api);
        assert_eq!(plugins.loaded_ids(), ["openac.rawbytes"], "{version}");
        plugins.queue_event(event.clone());
        plugins.pump(0.0, None, &mut api);
        plugins.shutdown(&mut api);
        let handed = raw_handed(&api, "event");
        assert_eq!(handed, [event.to_bytes_at(version)], "{version}");
        if version == API_CURRENT {
            assert_eq!(handed[0], event.to_bytes());
        } else {
            assert_ne!(handed[0], event.to_bytes(), "{version}");
            let Ok(Event::ObjectChanged(read)) = Event::from_bytes_at(&handed[0], version) else {
                panic!("{version}: an object change");
            };
            assert_eq!(read.current.map(|o| o.hook_item_types), Some(0));
        }
    }
}

/// A theme change reaches each plugin as its API version knows it, through
/// a real module: under Ember, `rawbytes` built for API 1.2 or 1.3 is handed
/// a kind it knows with Ember's name and colours, and reads the same from the
/// `ui_theme` import; built for this API it hears Ember itself.
#[test]
fn a_new_theme_reaches_each_plugin_as_its_api_version_knows_it() {
    use ac_plugin_ui::{ThemeKind, UiInput};
    for version in [ApiVersion::new(1, 2), ApiVersion::new(1, 3), API_CURRENT] {
        let root = Root::new(&format!("raw-theme-{version}"));
        install_built_for(&root.0, "rawbytes", version);
        let mut api = FakeSession::default();
        let mut plugins = session(&[&root.0], Some(&["openac.rawbytes"]));
        plugins.start(&mut api);
        assert_eq!(plugins.loaded_ids(), ["openac.rawbytes"], "{version}");
        api.ui.input(UiInput::Theme(ThemeKind::Ember));
        plugins.pump(0.0, None, &mut api);
        plugins.shutdown(&mut api);
        let info = ac_plugin::abi::ui_host::theme_info(ThemeKind::Ember);
        let event = Event::ThemeChanged(info.clone());
        let handed = raw_handed(&api, "event");
        assert_eq!(handed, [event.to_bytes_at(version)], "{version}");
        let Ok(Event::ThemeChanged(read)) = Event::from_bytes_at(&handed[0], version) else {
            panic!("{version}: a theme change");
        };
        let kind = if version == API_CURRENT {
            ac_plugin::abi::ui::ThemeKind::Ember
        } else {
            ac_plugin::abi::ui::ThemeKind::Moss
        };
        assert_eq!(read.kind, kind, "{version}");
        assert_eq!(read.display_name, "Ember", "{version}");
        assert_eq!(read.palette, info.palette, "{version}");
        assert!(
            api.logs.iter().any(|(id, _, line)| id == "openac.rawbytes"
                && *line == format!("ui_theme {kind:?} Ember")),
            "{version}: {:?}",
            api.logs
        );
    }
}

/// A plugin built for API 1.2 or 1.3 paints text without a font field, through a
/// real module, and the client reads it in the interface font; one built for
/// this API sends the field.
#[test]
fn an_older_plugins_canvas_text_reads_without_a_font() {
    use ac_plugin_ui::PaintCmd;
    for version in [ApiVersion::new(1, 2), ApiVersion::new(1, 3), API_CURRENT] {
        let root = Root::new(&format!("raw-paint-{version}"));
        install_built_for(&root.0, "rawbytes", version);
        let mut api = FakeSession::default();
        let mut plugins = session(&[&root.0], Some(&["openac.rawbytes"]));
        plugins.start(&mut api);
        assert!(plugins.handle_line(&format!("/rawpaint {version}"), &mut api));
        plugins.pump(0.0, None, &mut api);
        assert_eq!(
            plugins.loaded_ids(),
            ["openac.rawbytes"],
            "{version}: {:?}",
            api.logs
        );
        let canvas = api.ui.canvases().next().unwrap().clone();
        let [PaintCmd::Text { text, font, .. }] = canvas.paint.as_slice() else {
            panic!("{version}: {:?}", canvas.paint);
        };
        assert_eq!((text.as_str(), *font), ("raw", 0), "{version}");
        plugins.shutdown(&mut api);
    }
}

/// A plugin built for API 1.2 or 1.3 registers windows without a dock icon of
/// their own, through a real module, and the client reads the rest as sent; one
/// built for this API sends the path.
#[test]
fn an_older_plugins_window_reads_without_an_icon_file() {
    for version in [ApiVersion::new(1, 2), ApiVersion::new(1, 3), API_CURRENT] {
        let root = Root::new(&format!("raw-panel-{version}"));
        install_built_for(&root.0, "rawbytes", version);
        let mut api = FakeSession::default();
        let mut plugins = session(&[&root.0], Some(&["openac.rawbytes"]));
        plugins.start(&mut api);
        assert!(plugins.handle_line(&format!("/rawpanel {version}"), &mut api));
        plugins.pump(0.0, None, &mut api);
        assert_eq!(
            plugins.loaded_ids(),
            ["openac.rawbytes"],
            "{version}: {:?}",
            api.logs
        );
        let files: Vec<(String, Option<String>)> = api
            .ui
            .panels()
            .map(|p| (p.descriptor.title.clone(), p.descriptor.icon_file.clone()))
            .collect();
        let file = |path: &str| (version == API_CURRENT).then(|| path.to_owned());
        assert_eq!(
            files,
            [
                ("Raw".to_owned(), file("raw.png")),
                ("Raw Typed".to_owned(), file("rawtyped.png")),
            ],
            "{version}"
        );
        plugins.shutdown(&mut api);
    }
}

/// `uidemo` holds fonts through a real module: the bundled font in both
/// weights, a CFF OpenType file of its own, a file that is no font refused
/// without stopping it; a font held twice takes two releases; its text names
/// them; they go when it unloads.
#[test]
fn a_plugin_holds_fonts_through_a_real_module() {
    use ac_plugin_ui::PaintCmd;
    let root = Root::new("fonts");
    install(&root.0, "uidemo");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], Some(&["openac.uidemo"]));
    plugins.start(&mut api);
    assert_eq!(plugins.loaded_ids(), ["openac.uidemo"]);
    let line = api
        .logs
        .iter()
        .map(|(_, _, line)| line.as_str())
        .find(|line| line.starts_with("uidemo fonts:"))
        .expect("it reported its fonts");
    assert!(
        line.starts_with(
            "uidemo fonts: heading=true body=true own=true bad=false released=true count=3 own_size="
        ),
        "{line}"
    );
    assert_eq!(api.ui.font_count("openac.uidemo"), 3);
    plugins.pump(0.0, None, &mut api);
    assert!(
        api.logs
            .iter()
            .any(|(_, _, line)| line.contains("font 'fonts/bad.ttf'")),
        "the bad file is reported: {:?}",
        api.logs
    );
    let canvas = api.ui.canvases().next().unwrap().clone();
    let fonts: Vec<u32> = canvas
        .paint
        .iter()
        .filter_map(|c| match c {
            PaintCmd::Text { font, .. } if *font != 0 => Some(*font),
            _ => None,
        })
        .collect();
    assert_eq!(fonts.len(), 3, "{:?}", canvas.paint);
    plugins.shutdown(&mut api);
    assert_eq!(api.ui.font_count("openac.uidemo"), 0);
}

/// A loot classifier question reaches the classifier's plugin exactly as
/// its API version encodes it: `hello` asks `rawbytes`'s classifier, and a
/// `rawbytes` built for API 1.1 is handed the item record without the house
/// hook's item types, one built for 1.2 with it.
#[test]
fn a_loot_question_reaches_each_classifier_in_its_api_versions_encoding() {
    use ac_plugin::abi::callback::Callback;
    for version in [ApiVersion::new(1, 1), API_CURRENT] {
        let root = Root::new(&format!("raw-callback-{version}"));
        install(&root.0, "hello");
        install_built_for(&root.0, "rawbytes", version);
        let mut api = FakeSession::default();
        let mut plugins = session(&[&root.0], Some(&["openac.hello", "openac.rawbytes"]));
        plugins.start(&mut api);
        assert_eq!(plugins.loaded_ids(), ["openac.hello", "openac.rawbytes"]);
        assert!(plugins.handle_line("/hello classify openac.rawbytes/rules", &mut api));
        plugins.shutdown(&mut api);
        let handed = raw_handed(&api, "callback");
        assert_eq!(handed.len(), 1, "{version}");
        let Ok(Callback::LootClassify(question)) = Callback::from_bytes_at(&handed[0], version)
        else {
            panic!("{version}: a loot question in that version's encoding");
        };
        let asked = Callback::LootClassify(question);
        assert_eq!(handed[0], asked.to_bytes_at(version), "{version}");
        assert_eq!(
            handed[0] == asked.to_bytes(),
            version == API_CURRENT,
            "{version}"
        );
    }
}

#[test]
fn a_plugin_built_with_another_shape_of_an_import_it_uses_is_refused_at_load() {
    // The MossTank fault: `loot_corpses`'s reply gained a field under the
    // same API version, and a plugin built before it decoded it wrongly.
    let used = imported("hello")[0];
    let layout = edited_layout(|bytes, entry| bytes[entry(used) + 8] ^= 1);
    let (error, loaded) = load_hello_with_layout("layout-import", Some(&layout));
    assert_eq!(
        error.unwrap(),
        format!(
            "the .wasm was built against a different plugin API layout (the request or reply \
             of openac.{} differs from this client's); rebuild it against this client's SDK",
            used.name()
        )
    );
    // Nothing of it ran; the other plugin is untouched.
    assert_eq!(loaded, vec!["openac.probe"]);
}

#[test]
fn a_plugin_built_with_other_events_is_refused_at_load() {
    let layout = edited_layout(|bytes, _| bytes[0] ^= 1);
    let (error, _) = load_hello_with_layout("layout-core", Some(&layout));
    assert_eq!(
        error.unwrap(),
        "the .wasm was built against a different plugin API layout (its start record, events or \
         callbacks differ from this client's); rebuild it against this client's SDK"
    );
}

#[test]
fn a_plugin_is_not_refused_for_an_import_it_does_not_use() {
    // Built before an import was added (its SDK's table lacks it), or with
    // another shape of one it never calls: it decodes nothing of it.
    let used = imported("hello");
    let unused: Vec<Import> = Import::ALL
        .iter()
        .copied()
        .filter(|import| !used.contains(import))
        .take(2)
        .collect();
    let layout = edited_layout(|bytes, entry| {
        bytes[entry(unused[0]) + 8] ^= 1;
        let missing = entry(unused[1]);
        bytes.drain(missing..missing + 16);
    });
    let (error, loaded) = load_hello_with_layout("layout-unused", Some(&layout));
    assert_eq!(error, None);
    assert_eq!(loaded, vec!["openac.hello", "openac.probe"]);
}

#[test]
fn a_plugin_without_a_layout_fingerprint_is_refused_at_load() {
    // Built by an SDK from before the fingerprint: refused while API 1.0 is
    // unfrozen, since its records may differ from this client's.
    let (error, loaded) = load_hello_with_layout("layout-none", None);
    assert_eq!(
        error.unwrap(),
        "the .wasm was built against a different plugin API layout (it has no openac.layout \
         section: an SDK from before layout fingerprints); rebuild it against this client's SDK"
    );
    assert_eq!(loaded, vec!["openac.probe"]);
}

#[test]
fn a_malformed_layout_fingerprint_is_refused_at_load() {
    let (error, _) = load_hello_with_layout("layout-bad", Some(b"1.0"));
    assert_eq!(
        error.unwrap(),
        "the .wasm was built against a different plugin API layout (its openac.layout section \
         is malformed); rebuild it against this client's SDK"
    );
}

#[test]
fn an_import_this_client_does_not_have_is_named_at_load() {
    let root = Root::new("newer");
    let folder = root.0.join("future");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("future.wasm"),
        module_importing("teleport_anywhere"),
    )
    .unwrap();
    std::fs::write(
        folder.join("plugin.json"),
        r#"{ "id": "openac.future", "displayName": "Future", "version": "1.0.0", "entry": "future.wasm", "apiVersion": "1.0" }"#,
    )
    .unwrap();
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    assert_eq!(
        failed(&plugins.take_reports(), "openac.future").unwrap(),
        "imports openac.teleport_anywhere, which API 1.21 of this client does not have (the plugin was \
         built for API 1.0)"
    );
}

fn misbehave_session(tag: &str, settings: &[(&str, &str)]) -> (Root, PluginSession, FakeSession) {
    let root = Root::new(tag);
    install(&root.0, "misbehave");
    install(&root.0, "hello");
    let mut declared = std::collections::BTreeMap::new();
    declared.insert(
        "openac.misbehave".to_owned(),
        settings
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
    );
    let mut options = options(&[&root.0], Some(&["openac.misbehave", "openac.hello"]));
    options.settings = PluginSessionSettings::from_map(&declared);
    let mut plugins = PluginSession::new(short_engine(), options);
    let mut api = FakeSession::default();
    plugins.start(&mut api);
    (root, plugins, api)
}

fn crash(order: &str) -> String {
    let (_root, mut plugins, mut api) = misbehave_session(&format!("crash-{order}"), &[]);
    plugins.take_reports();
    assert!(plugins.handle_line(&format!("/crash {order}"), &mut api));
    let error = failed(&plugins.take_reports(), "openac.misbehave").unwrap();
    // Unloaded, its verb released, the other plugin untouched and ticking.
    assert_eq!(plugins.loaded_ids(), vec!["openac.hello"]);
    assert!(!plugins.claims_line("/crash"));
    plugins.pump(0.015, None, &mut api);
    assert!(plugins.handle_line("/hello ticks", &mut api));
    assert_eq!(api.posts.last().unwrap(), "hello: 1 ticks");
    error
}

#[test]
fn a_panic_unloads_only_that_plugin_and_reports_the_message() {
    let error = crash("panic");
    assert!(
        error.starts_with("plugin 'openac.misbehave' stopped: panicked: ")
            && error.contains("misbehave was told to panic"),
        "{error}"
    );
}

/// An endless loop is stopped at the call's deadline,
/// with the entry call it was in.
#[test]
fn an_endless_loop_is_stopped_at_its_deadline() {
    let started = std::time::Instant::now();
    assert_eq!(
        crash("loop"),
        "plugin 'openac.misbehave' stopped: ran for more than 1 s in one call (it looks stuck) \
         in event command; last imports: none"
    );
    // Never before the deadline; soon after it (the epoch ticks every
    // 10 ms; the test machine may be busy).
    let took = started.elapsed();
    assert!(
        took >= TEST_DEADLINE && took < TEST_DEADLINE * 10,
        "{took:?}"
    );
}

/// The client's time on the disk is not the plugin's, up to its allowance
/// (five call deadlines): a plugin writing a file in an endless loop is
/// still stopped, but later than a plain loop, its deadline moved on by
/// the writes.
#[test]
fn an_endless_write_loop_is_stopped_after_its_disk_allowance() {
    let root = Root::new("crash-write-loop");
    install(&root.0, "misbehave");
    let mut options = options(&[&root.0], Some(&["openac.misbehave"]));
    options.storage.plugin_data = Some(root.0.join("data"));
    let mut plugins = PluginSession::new(short_engine(), options);
    let mut api = FakeSession::default();
    plugins.start(&mut api);
    plugins.take_reports();
    let started = std::time::Instant::now();
    assert!(plugins.handle_line("/crash write-loop", &mut api));
    let took = started.elapsed();
    let error = failed(&plugins.take_reports(), "openac.misbehave").unwrap();
    assert!(
        error.starts_with(
            "plugin 'openac.misbehave' stopped: ran for more than 1 s in one call (it looks \
             stuck) in event command; last imports: storage_write \u{d7}"
        ),
        "{error}"
    );
    assert!(
        took >= TEST_DEADLINE * 2 && took < TEST_DEADLINE * 30,
        "{took:?}"
    );
}

/// A misbehaving plugin on `engine` with its slow log at `slow_log`, and a
/// client whose clock runs (the `slow` chat line works by it).
fn chat_misbehave(
    tag: &str,
    engine: Arc<PluginEngine>,
    slow_log: Option<std::time::Duration>,
) -> (Root, PluginSession, FakeSession) {
    let root = Root::new(tag);
    install(&root.0, "misbehave");
    let mut options = options(&[&root.0], Some(&["openac.misbehave"]));
    options.slow_log = slow_log;
    let mut plugins = PluginSession::new(engine, options);
    let mut api = FakeSession {
        clock: true,
        ..FakeSession::default()
    };
    plugins.start(&mut api);
    assert_eq!(plugins.loaded_ids(), ["openac.misbehave"]);
    plugins.take_reports();
    (root, plugins, api)
}

fn say_to(plugins: &mut PluginSession, api: &mut FakeSession, text: &str) {
    plugins.queue_chat(ChatLine {
        text: text.to_owned(),
        display_text: text.to_owned(),
        ..ChatLine::default()
    });
    plugins.deliver(api);
}

/// A call stopped at its deadline names the entry call and the client
/// functions it called last, with their counts, in the report (the status
/// file's `pluginFailed`) and in the log: a fault on a live server
/// otherwise says nothing of where to look.
#[test]
fn a_stuck_call_names_the_call_and_its_last_imports() {
    let (_root, mut plugins, mut api) = chat_misbehave("stuck-named", short_engine(), None);
    say_to(&mut plugins, &mut api, "burn");
    let expected = "plugin 'openac.misbehave' stopped: ran for more than 1 s in one call (it \
                    looks stuck) in event chat line; last imports: host_setting \u{d7}1, \
                    host_window_attached \u{d7}3, host_clock \u{d7}2";
    assert_eq!(
        failed(&plugins.take_reports(), "openac.misbehave").as_deref(),
        Some(expected)
    );
    assert!(
        api.logs
            .iter()
            .any(|(id, level, m)| id == "openac.misbehave"
                && *level == LogLevel::Error
                && m == expected),
        "{:?}",
        api.logs
    );
    assert!(plugins.loaded_ids().is_empty());
}

/// The imports of the `slow` chat line: the known pattern, then the clock
/// read as often as the work took (`host_clock ×N`).
const SLOW_IMPORTS: &str = "host_setting \u{d7}1, host_window_attached \u{d7}3, host_clock \u{d7}";

/// The slow log (`OPENAC_PLUGIN_SLOW_LOG`): a call over the threshold is
/// reported with its entry call, its time and its imports; calls under it,
/// and every call with the log off, are not.
#[test]
fn the_slow_log_reports_calls_over_its_threshold() {
    let slow_reports = |plugins: &mut PluginSession| -> Vec<(String, String)> {
        plugins
            .take_reports()
            .into_iter()
            .filter_map(|r| match r {
                PluginReport::SlowCall { id, message } => Some((id, message)),
                _ => None,
            })
            .collect()
    };

    let threshold = std::time::Duration::from_millis(50);
    let (_root, mut plugins, mut api) = chat_misbehave("slow-log", engine(), Some(threshold));
    say_to(&mut plugins, &mut api, "slow");
    let reports = slow_reports(&mut plugins);
    assert_eq!(reports.len(), 1, "{reports:?}");
    let (id, message) = &reports[0];
    assert_eq!(id, "openac.misbehave");
    let took = plugins.last_call_time("openac.misbehave").expect("loaded");
    assert!(took > threshold, "{took:?}");
    let expected = format!(
        "event chat line took {:.1} ms (client ",
        took.as_secs_f64() * 1000.0
    );
    assert!(message.starts_with(&expected), "{message}");
    // The client's share names the import it spent longest on; the
    // plugin's busy loop reads the clock most.
    assert!(
        message.contains(" ms, most in host_clock \u{d7}"),
        "{message}"
    );
    assert!(
        message.contains(&format!("); imports: {SLOW_IMPORTS}")),
        "{message}"
    );
    // A tick that does next to nothing stays under the threshold.
    plugins.pump(0.015, None, &mut api);
    assert!(slow_reports(&mut plugins).is_empty());

    let (_root, mut plugins, mut api) = chat_misbehave("slow-log-off", engine(), None);
    say_to(&mut plugins, &mut api, "slow");
    assert!(slow_reports(&mut plugins).is_empty());
}

/// A known-spell list of 730 self buffs (a high-level caster's) reaches the
/// plugin whole, as full records (`spells_known`) and as ids
/// (`spells_known_ids`). What each costs the plugin was measured with the
/// old fuel metering.
#[test]
fn the_known_spell_lists_reach_the_plugin_as_records_and_ids() {
    const KNOWN: u32 = 730;
    let root = Root::new("known-lists");
    install(&root.0, "probe");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    for (known, command) in [(KNOWN, "known"), (0, "known"), (KNOWN, "known-ids")] {
        api.known = known;
        assert!(plugins.handle_line(&format!("/probe {command} 1"), &mut api));
        assert!(
            api.messages("openac.probe")
                .contains(&format!("probe {command}: {known}")),
            "{:?}",
            api.messages("openac.probe")
        );
    }
    plugins.shutdown(&mut api);
}

/// The whole spell table (6266 records in the retail dats) in one command:
/// the SDK reads it page by page (the one-reply table once ran out of the
/// old fuel budget live).
#[test]
fn the_whole_spell_table_is_read_in_one_call_page_by_page() {
    let root = Root::new("spell-pages");
    install(&root.0, "probe");
    let mut api = FakeSession {
        spell_table: 6266,
        ..FakeSession::default()
    };
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    assert!(plugins.handle_line("/probe spells", &mut api));
    assert!(
        plugins
            .take_reports()
            .iter()
            .all(|r| !matches!(r, PluginReport::Failed { .. }))
    );
    assert!(
        api.messages("openac.probe")
            .contains(&"probe census spells_all: 6266 spells".to_owned()),
        "{:?}",
        api.messages("openac.probe")
    );
    plugins.shutdown(&mut api);
}

/// The landscape reads through a real module (the parity relay, which calls
/// a client function by name): the request reaches the client as the plugin
/// encoded it, and the client's answers reach the plugin whole.
#[test]
fn the_landscape_reads_reach_a_real_plugin() {
    use ac_plugin::abi::world::{LandblockTerrain, TerrainColor};
    let root = Root::new("landscape");
    install(&root.0, "parity");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    let hex = |bytes: &[u8]| -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() };
    let unhex = |text: &str| -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
            .collect()
    };
    let mut reply = |seq: u32, import: Import, request: &[u8]| -> Vec<u8> {
        let line = format!("/parity call {seq} {} {}", import.name(), hex(request));
        assert!(plugins.handle_line(&line, &mut api));
        let prefix = format!("parity reply {seq} ");
        let messages = api.messages("openac.parity");
        let answer = messages
            .iter()
            .find_map(|m| m.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("no reply {seq}: {messages:?}"));
        unhex(answer)
    };
    let asked: Vec<u16> = vec![0xA9B4, 0x01B4];
    let terrain =
        Vec::<LandblockTerrain>::from_bytes(&reply(1, Import::LandscapeTerrain, &asked.to_bytes()))
            .unwrap();
    let answered: Vec<(u16, usize, f32)> = terrain
        .iter()
        .map(|t| {
            (
                t.landblock,
                t.vertices.len(),
                t.vertex(8, 8).unwrap().height_meters,
            )
        })
        .collect();
    assert_eq!(
        answered,
        [
            (0xA9B4, 81, f32::from(0xA9B4u16)),
            (0x01B4, 81, f32::from(0x01B4u16))
        ]
    );
    let palette =
        Vec::<TerrainColor>::from_bytes(&reply(2, Import::LandscapeTerrainPalette, &[])).unwrap();
    assert_eq!(palette.len(), 1);
    assert_eq!((palette[0].rgb, palette[0].map_rgb), (0x5A_5E30, 0x64_9664));
    assert_eq!(palette[0].name.as_deref(), Some("Grassland"));
    plugins.shutdown(&mut api);
}

/// OpenAC `ChatSuppressionFilterTests` across real plugins: filters run in
/// registration order across plugins and the first rejection decides; a
/// filter that faults suppresses nothing (here its plugin is unloaded)
/// and the next one is still asked; removing a filter
/// stops it suppressing; unloading takes a plugin's filters with it.
#[test]
fn chat_filters_drop_lines_in_registration_order_and_a_faulting_one_drops_nothing() {
    let (_root, mut plugins, mut api) = misbehave_session("filters", &[]);
    let line = |text: &str| ChatLine {
        kind: 4,
        text: text.to_owned(),
        ..ChatLine::default()
    };
    assert!(!plugins.filters_chat());
    assert!(plugins.handle_line("/crash filter", &mut api));
    assert!(plugins.handle_line("/hello filter noise", &mut api));
    assert!(plugins.filters_chat());
    plugins.take_reports();
    // The misbehaving filter is asked first, faults and keeps the line;
    // hello's, asked next, drops it.
    assert!(plugins.filter_chat(&line("noise to drop"), &mut api));
    let error = failed(&plugins.take_reports(), "openac.misbehave").unwrap();
    assert!(error.contains("misbehave's filter panicked"), "{error}");
    assert_eq!(plugins.loaded_ids(), ["openac.hello"]);
    assert!(!plugins.filter_chat(&line("signal to keep"), &mut api));
    // A status notice is offered under its own kind.
    let status = ChatLine {
        kind: ac_plugin::abi::types::STATUS_TEXT_KIND,
        ..line("noise in the status")
    };
    assert!(plugins.filter_chat(&status, &mut api));
    assert!(plugins.handle_line("/hello unfilter", &mut api));
    assert_eq!(api.posts.last().unwrap(), "hello unfiltered: true");
    assert!(!plugins.filters_chat());
    assert!(!plugins.filter_chat(&line("noise kept now"), &mut api));
    assert!(plugins.handle_line("/hello filter noise", &mut api));
    plugins.request_reload("openac.hello");
    plugins.pump(0.0, None, &mut api);
    assert!(
        !plugins.filters_chat(),
        "a reload starts without the filter"
    );
    plugins.shutdown(&mut api);
}

/// OpenAC `RuntimeWorldEntityProjectionTests` (a late subscriber gets every
/// entity replayed, each once): a plugin enabled into a populated world
/// hears `EntitySpawned` for each object already there; a spawn of one of
/// them queued in the same pass is not delivered again, a new one is.
#[test]
fn a_plugin_enabled_late_hears_every_entity_once() {
    use ac_plugin::abi::Event;
    use ac_plugin::abi::world::EntitySnapshot;
    let entity = |id: u32| EntitySnapshot {
        id,
        source_id: 0x7000_0000 | id,
        position: (1.0, 2.0, 3.0),
        rotation: (0.0, 0.0, 0.0, 1.0),
    };
    let root = Root::new("entities");
    install(&root.0, "probe");
    let mut api = FakeSession {
        entities: vec![entity(1), entity(2)],
        ..FakeSession::default()
    };
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    assert!(plugins.handle_line("/probe events", &mut api));
    assert!(
        api.messages("openac.probe")
            .contains(&"probe events: EntitySpawned, EntitySpawned".to_owned())
    );
    plugins.queue_event(Event::EntitySpawned(entity(2)));
    plugins.queue_event(Event::EntitySpawned(entity(3)));
    plugins.pump(0.0, None, &mut api);
    assert!(plugins.handle_line("/probe events", &mut api));
    assert_eq!(
        api.messages("openac.probe").last().unwrap(),
        "probe counted: {\"EntitySpawned\": 1}"
    );
    // Later passes deliver every spawn.
    plugins.queue_event(Event::EntitySpawned(entity(2)));
    plugins.pump(0.0, None, &mut api);
    assert!(plugins.handle_line("/probe events", &mut api));
    assert_eq!(
        api.messages("openac.probe").last().unwrap(),
        "probe counted: {\"EntitySpawned\": 1}"
    );
    plugins.shutdown(&mut api);
}

#[test]
fn memory_past_the_manifest_cap_stops_the_plugin() {
    assert_eq!(
        crash("oom"),
        "plugin 'openac.misbehave' stopped: ran out of memory (its limit is 16 MiB)"
    );
}

#[test]
fn a_refusal_or_panic_at_start_fails_the_load_and_releases_its_verbs() {
    let (_root, mut plugins, _api) = misbehave_session("refuse", &[("refuse", "no profile")]);
    assert_eq!(
        failed(&plugins.take_reports(), "openac.misbehave").unwrap(),
        "no profile"
    );
    assert!(!plugins.claims_line("/crash"));
    assert_eq!(plugins.loaded_ids(), vec!["openac.hello"]);

    let (_root, mut plugins, _api) = misbehave_session("enable-panic", &[("panic-on-enable", "")]);
    let error = failed(&plugins.take_reports(), "openac.misbehave").unwrap();
    assert!(
        error.starts_with("panicked: ") && error.contains("misbehave panicked in enable"),
        "{error}"
    );
    assert!(!plugins.claims_line("/crash"));
}

#[test]
fn a_trap_in_a_tick_unloads_and_plugin_reload_brings_it_back() {
    let (_root, mut plugins, mut api) = misbehave_session("tick", &[("panic-on-tick", "3")]);
    plugins.take_reports();
    plugins.pump(0.060, None, &mut api);
    let error = failed(&plugins.take_reports(), "openac.misbehave").unwrap();
    assert!(error.contains("misbehave panicked on tick 3"), "{error}");
    assert_eq!(plugins.loaded_ids(), vec!["openac.hello"]);

    // No automatic restart; /plugin reload loads it fresh at the next pump.
    assert!(plugins.claims_line("/plugin reload openac.misbehave"));
    assert!(plugins.handle_line("/plugin reload openac.misbehave", &mut api));
    assert!(plugins.take_reports().is_empty());
    plugins.pump(0.0, None, &mut api);
    assert_eq!(
        plugins.take_reports(),
        vec![PluginReport::Loaded {
            id: "openac.misbehave".into()
        }]
    );
    assert_eq!(api.posts.last().unwrap(), "Reloaded Misbehave 0.1.0.");
    // It was unloaded, so it comes back at the end of the load order.
    assert_eq!(
        plugins.loaded_ids(),
        vec!["openac.hello", "openac.misbehave"]
    );
    assert!(plugins.claims_line("/crash"));

    assert!(plugins.handle_line("/plugin", &mut api));
    assert_eq!(
        api.posts[api.posts.len() - 3..],
        [
            "Plugins:".to_owned(),
            "  openac.hello 0.1.0 (Hello): loaded".to_owned(),
            "  openac.misbehave 0.1.0 (Misbehave): loaded".to_owned(),
        ]
    );
    // A loaded plugin reloaded keeps its place.
    plugins.request_reload("openac.hello");
    plugins.pump(0.0, None, &mut api);
    assert_eq!(
        plugins.loaded_ids(),
        vec!["openac.hello", "openac.misbehave"]
    );
}

#[test]
fn per_session_settings_reach_only_their_plugin() {
    let root = Root::new("settings");
    install(&root.0, "probe");
    install(&root.0, "hello");
    let declared = std::collections::BTreeMap::from([
        (
            "openac.probe".to_owned(),
            std::collections::BTreeMap::from([("label".to_owned(), "bot-1".to_owned())]),
        ),
        (
            "openac.hello".to_owned(),
            std::collections::BTreeMap::from([("greeting".to_owned(), "Well met".to_owned())]),
        ),
    ]);
    let mut options = options(&[&root.0], None);
    options.settings = PluginSessionSettings::from_map(&declared);
    let mut plugins = PluginSession::new(engine(), options);
    let mut api = FakeSession::default();
    plugins.start(&mut api);
    assert!(
        api.messages("openac.probe")
            .contains(&"probe enable: character=none label=bot-1 window=false".to_owned())
    );
    assert!(plugins.handle_line("/hello", &mut api));
    assert_eq!(
        api.posts.last().unwrap(),
        "Well met, stranger! (no window is attached)"
    );
}

/// The parity harness in small: the same scripted run of the
/// probe plugin with a window attached and without one; the transcripts
/// may differ only where an import's answer depends on the window.
#[test]
fn the_probe_transcript_is_the_same_with_and_without_a_window() {
    fn run(window: bool) -> Vec<String> {
        let root = Root::new(&format!("parity-{window}"));
        install(&root.0, "probe");
        let mut api = FakeSession {
            window,
            character: Some(CharacterInfo {
                id: 0x5000_0002,
                name: "Horan".into(),
                world: "Local".into(),
                ..CharacterInfo::default()
            }),
            ..FakeSession::default()
        };
        let mut plugins = session(&[&root.0], None);
        plugins.start(&mut api);
        for _ in 0..150 {
            plugins.pump(0.010, Some(1), &mut api);
        }
        assert!(plugins.handle_line("/probe now", &mut api));
        plugins.shutdown(&mut api);
        api.messages("openac.probe")
    }
    let windowed = run(true);
    let windowless = run(false);
    assert_eq!(windowed.len(), windowless.len());
    for (a, b) in windowed.iter().zip(&windowless) {
        // Allowed difference: host_window_attached's answer.
        assert_eq!(
            a.replace("window=true", "window=?"),
            b.replace("window=false", "window=?")
        );
    }
    assert!(windowless.contains(&"probe stop: ticks=100".to_owned()));
}

/// The census: every import, its permission (`-` for none) and
/// whether its answer depends on a window (`window`), in table order, as
/// `tests/import_census.txt` lists them. Adding an import, or making one
/// window-dependent, fails here until that list (and the probe harness's
/// allowed differences) is updated on purpose.
#[test]
fn import_census() {
    let census: Vec<String> = Import::ALL
        .iter()
        .map(|i| {
            let permission = i.permission().map_or("-", |p| p.name());
            let window = if i.needs_window() { " window" } else { "" };
            format!("{} {permission}{window}", i.name())
        })
        .collect();
    let expected: Vec<&str> = include_str!("import_census.txt")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    assert_eq!(census, expected);
}

/// A window's typed bindings answer through a real module: a checkbox whose
/// state is unset draws from `OptionalBool` and sends a `BoolAction`, and a
/// colour picker sends its pick back as a `UintAction`.
#[test]
fn typed_bool_and_uint_actions_reach_a_real_plugin() {
    use ac_plugin_ui::{ActionValue, UiInput, UiValue};
    let root = Root::new("typed-actions");
    install(&root.0, "uidemo");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], Some(&["openac.uidemo"]));
    plugins.start(&mut api);
    assert!(plugins.handle_line("/uidemo typed", &mut api));
    let panel = api
        .ui
        .panels()
        .find(|p| p.descriptor.window_id == "typed")
        .expect("the typed window")
        .clone();
    assert_eq!(
        panel.values.get("Maybe"),
        Some(&UiValue::OptionalBool(None))
    );
    assert_eq!(
        panel.values.get("Colour"),
        Some(&UiValue::Uint(0xFF33_6699))
    );
    for (handler, value) in [
        ("SetFlag", ActionValue::Bool(true)),
        ("SetFlag", ActionValue::Bool(false)),
        ("SetColour", ActionValue::Uint(0x8011_2233)),
    ] {
        api.ui.input(UiInput::Action {
            panel: panel.id,
            handler: handler.to_owned(),
            value,
        });
    }
    plugins.pump(0.0, None, &mut api);
    let heard: Vec<&str> = api
        .logs
        .iter()
        .map(|(_, _, line)| line.as_str())
        .filter(|line| line.starts_with("uidemo typed Set"))
        .collect();
    assert_eq!(
        heard,
        [
            "uidemo typed SetFlag Some(true)",
            "uidemo typed SetFlag Some(false)",
            "uidemo typed SetColour Some(\"80112233\")",
        ]
    );
    plugins.shutdown(&mut api);
}

/// A window's own dock icon, through a real module: a file in the plugin's
/// folder reaches the window's view, with its light version; one that breaks the
/// rules leaves the slot to the next icon and says why; both go with the plugin.
#[test]
fn a_windows_own_icon_file_reaches_its_view() {
    let pixels = vec![200_u8; 64 * 64 * 4];
    let good = ac_bits::png::encode_rgba(64, 64, &pixels);
    let wrong_size = ac_bits::png::encode_rgba(8, 8, &[200_u8; 8 * 8 * 4]);
    let root = Root::new("window-icon");
    let folder = install(&root.0, "rawbytes");
    std::fs::write(folder.join("raw.png"), &good).unwrap();
    std::fs::write(folder.join("raw.light.png"), &good).unwrap();
    std::fs::write(folder.join("rawtyped.png"), &wrong_size).unwrap();
    let mut api = FakeSession::default();
    api.ui.set_file_images(Some(std::sync::Arc::new(
        ac_plugin::file_image::PluginFileImageLoader::new(),
    )));
    let mut plugins = session(&[&root.0], Some(&["openac.rawbytes"]));
    plugins.start(&mut api);
    assert!(plugins.handle_line(&format!("/rawpanel {API_CURRENT}"), &mut api));
    plugins.pump(0.0, None, &mut api);
    let panels: Vec<_> = api.ui.panels().cloned().collect();
    let icon = panels[0].window_icon.as_ref().expect("the file was read");
    assert_eq!(icon.named.as_ref().map(|i| i.width), Some(64));
    assert!(icon.light.is_some() && icon.dark.is_none());
    assert_eq!(panels[1].window_icon, None);
    assert!(
        api.logs
            .iter()
            .any(|(_, _, line)| line.contains("plugin icon 'openac.rawbytes/rawtyped.png' ignored")),
        "{:?}",
        api.logs
    );
    plugins.shutdown(&mut api);
    assert_eq!(api.ui.panels().count(), 0);
}

/// A plugin installed with an `icon.png` has it on its windows. dock
/// buttons (OpenAC `RetailUiRuntime.ResolvePluginFileIcon`); one without,
/// or with a file the icon rules refuse, has none and the dock falls back
/// to the descriptor's icon. Unloading forgets it.
#[test]
fn a_plugins_icon_png_reaches_its_windows() {
    let pixels: Vec<u8> = (0..64 * 64)
        .flat_map(|i: u32| [(i % 64) as u8, (i / 64) as u8, 200, 255])
        .collect();
    let png = ac_bits::png::encode_rgba(64, 64, &pixels);
    let cases: [(&str, Option<Vec<u8>>, bool); 3] = [
        ("icon-valid", Some(png), true),
        ("icon-none", None, false),
        (
            "icon-small",
            Some(ac_bits::png::encode_rgba(2, 2, &[9; 16])),
            false,
        ),
    ];
    for (tag, file, shown) in cases {
        let root = Root::new(tag);
        let folder = install(&root.0, "uidemo");
        if let Some(bytes) = &file {
            std::fs::write(folder.join(ac_plugin::icon::ICON_FILE_NAME), bytes).unwrap();
        }
        let mut api = FakeSession::default();
        let mut plugins = session(&[&root.0], None);
        plugins.start(&mut api);
        let panel = api.ui.panels().next().unwrap().clone();
        assert_eq!(panel.file_icon.is_some(), shown, "{tag}");
        if let Some(icon) = &panel.file_icon {
            assert_eq!((icon.width, icon.height), (64, 64));
            assert_eq!(*icon.rgba, pixels);
        }
        plugins.shutdown(&mut api);
        assert!(api.ui.panels().next().is_none());
    }
}

/// `uidemo` (plugin UI): its window, canvas, image and label are the
/// session's state, the same with no window; a window that attaches
/// mid-run gets them from the snapshot; the player's input reaches the
/// plugin as UI events; unloading takes everything down.
#[test]
fn uidemo_keeps_its_ui_in_the_session_with_or_without_a_window() {
    use ac_plugin_ui::{
        ActionValue, ClientWindow, PluginUiView, PointerEvent, PointerKind, UiInput, UiValue,
    };
    let root = Root::new("uidemo");
    install(&root.0, "uidemo");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    assert_eq!(
        plugins.take_reports(),
        vec![PluginReport::Loaded {
            id: "openac.uidemo".into()
        }]
    );
    // Headless: the window exists and answers, the canvas is painted.
    assert!(
        api.messages("openac.uidemo").contains(
            &"uidemo enable: panel shown=true exists=true ping-control=true canvas=180x110 \
          visible=true listening=true measure=0x0 images=1 window=false"
                .to_owned()
        )
    );
    let panel = api.ui.panels().next().unwrap().clone();
    assert_eq!(panel.window_name(), "plugin:openac.uidemo:main");
    assert_eq!(panel.owner.display_name, "UI Demo");
    assert_eq!(
        panel.values.get("VolumeText"),
        Some(&UiValue::Text("Volume: 50".into()))
    );
    let canvas = api.ui.canvases().next().unwrap().clone();
    assert!(!canvas.paint.is_empty());
    assert!(canvas.takes_input());

    // In the world: the label goes up over the character.
    api.character = Some(CharacterInfo {
        id: 0x5000_000B,
        name: "+Horan".into(),
        world: "Local".into(),
        ..CharacterInfo::default()
    });
    plugins.pump(0.015, Some(1), &mut api);
    let labels = api.ui.merged_labels();
    assert_eq!(labels.len(), 1);
    assert_eq!(
        (labels[0].object_id, labels[0].text.as_str()),
        (0x5000_000B, "uidemo")
    );
    assert_eq!(api.ui.merged_triangles().len(), 1);
    let icons = api.ui.merged_icons();
    assert_eq!(icons.len(), 1);
    assert_eq!(icons[0].owner, "openac.uidemo");
    assert_eq!(
        icons[0].icon.anchor,
        ac_plugin_ui::MarkerAnchor::Object(0x5000_000B)
    );
    assert_eq!(api.ui.merged_shapes().len(), 1);

    // The player's input reaches the plugin with its next pump.
    api.ui.input(UiInput::Action {
        panel: panel.id,
        handler: "Ping".into(),
        value: ActionValue::None,
    });
    api.ui.input(UiInput::Action {
        panel: panel.id,
        handler: "SetVolume".into(),
        value: ActionValue::Float(80.0),
    });
    api.ui.input(UiInput::Pointer {
        canvas: canvas.id,
        event: PointerEvent {
            kind: PointerKind::Down,
            x: 40.0,
            y: 50.0,
            button: 1,
            modifiers: 0,
            wheel_delta: 0,
        },
        place: None,
    });
    plugins.pump(0.0, Some(1), &mut api);
    let messages = api.messages("openac.uidemo");
    assert!(messages.contains(
        &"uidemo ui SetVolume: pings=1 label=true volume=80 selected=-1 submitted=[]".to_owned()
    ));
    assert!(messages.contains(&"uidemo pointer kind=0 at 40,50 button=1".to_owned()));
    assert_eq!(
        api.ui.panels().next().unwrap().values.get("VolumeText"),
        Some(&UiValue::Text("Volume: 80".into()))
    );

    // No window: the client's windows are unavailable.
    assert!(plugins.handle_line("/uidemo inventory", &mut api));
    assert_eq!(
        api.messages("openac.uidemo").last().unwrap(),
        "uidemo inventory toggled: visible=false"
    );

    // A window attaches mid-run: it gets everything from the snapshot.
    api.ui.take_changes();
    let mut view = PluginUiView::new();
    view.apply_all(api.ui.snapshot());
    assert_eq!(view.panels.len(), 1);
    assert_eq!(view.canvases.len(), 1);
    assert_eq!(view.images.len(), 1);
    assert_eq!(view.labels.len(), 1);
    api.window = true;
    api.ui.set_window_attached(true);
    api.ui.input(UiInput::ClientWindows {
        mounted: ClientWindow::ALL.iter().fold(0, |m, w| m | w.bit()),
        visible: 0,
    });
    plugins.set_window_attached(true);
    plugins.pump(0.0, Some(1), &mut api);
    assert!(plugins.handle_line("/uidemo inventory", &mut api));
    assert_eq!(
        api.messages("openac.uidemo").last().unwrap(),
        "uidemo inventory toggled: visible=true"
    );
    // The window hears the request and the values since the snapshot.
    view.apply_all(api.ui.take_changes());
    assert_eq!(
        view.take_client_requests(),
        vec![(
            ClientWindow::Inventory,
            ac_plugin_ui::ClientWindowAction::Toggle
        )]
    );

    // Unloaded: its UI goes with it.
    plugins.shutdown(&mut api);
    assert_eq!(api.ui.panels().count(), 0);
    assert_eq!(api.ui.canvases().count(), 0);
    assert!(api.ui.merged_labels().is_empty());
    assert_eq!(api.ui.image_count("openac.uidemo"), 0);
}

/// What a window's text field tells reaches the plugin as an action, and
/// the values the plugin sets while it answers say it knew that text; those
/// it set before do not, although both were waiting together.
#[test]
fn a_plugins_values_say_which_field_text_it_had_heard() {
    use ac_plugin_ui::{ActionValue, UiChange, UiInput, UiValue};
    let root = Root::new("uidemo-field-text");
    install(&root.0, "uidemo");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    let panel = api.ui.panels().next().unwrap().id;
    api.ui.take_changes();
    let volume = |value| UiInput::Action {
        panel,
        handler: "SetVolume".into(),
        value: ActionValue::Float(value),
    };
    api.ui.input(volume(30.0));
    api.ui.input(UiInput::FieldText {
        panel,
        handler: "Submit".into(),
        text: "hi".into(),
        number: 7,
    });
    api.ui.input(volume(80.0));
    plugins.pump(0.0, Some(1), &mut api);
    let messages = api.messages("openac.uidemo");
    assert!(
        messages
            .iter()
            .any(|m| m.starts_with("uidemo ui Submit:") && m.ends_with(r#"submitted=["hi"]"#)),
        "{messages:?}"
    );
    let volumes: Vec<(UiValue, u32)> = api
        .ui
        .take_changes()
        .into_iter()
        .filter_map(|change| match change {
            UiChange::PanelValues { values, heard, .. } => Some((values, heard)),
            _ => None,
        })
        .flat_map(|(values, heard)| {
            values
                .into_iter()
                .filter(|(name, _)| name == "Volume")
                .map(move |(_, value)| (value, heard))
        })
        .collect();
    assert_eq!(
        volumes,
        [(UiValue::Float(30.0), 0), (UiValue::Float(80.0), 7)]
    );
}

/// A held pointer's release reaches the plugin through the session measured
/// from where the canvas is now, not from where the window still had it:
/// the window follows the plugin's moves a moment late. `uidemo`'s canvas
/// (180 x 110, top-right, offset -220, 40) is at (400, 40) on an 800 x 600
/// layer; the window still had it 30 to the left. A press stays as the
/// player saw it.
#[test]
fn the_session_hands_a_held_pointer_over_measured_from_the_canvass_latest_place() {
    use ac_plugin_ui::{CanvasPlace, PointerEvent, PointerKind, UiInput};
    let root = Root::new("uidemo-placed");
    install(&root.0, "uidemo");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    let canvas = api.ui.canvases().next().unwrap().id;
    let place = CanvasPlace {
        origin: (370.0, 40.0),
        layer: (800.0, 600.0),
    };
    for kind in [PointerKind::Down, PointerKind::Up] {
        api.ui.input(UiInput::Pointer {
            canvas,
            event: PointerEvent {
                kind,
                x: 40.0,
                y: 50.0,
                button: 1,
                modifiers: 0,
                wheel_delta: 0,
            },
            place: Some(place),
        });
    }
    plugins.pump(0.0, Some(1), &mut api);
    let heard: Vec<String> = api
        .messages("openac.uidemo")
        .into_iter()
        .filter(|m| m.starts_with("uidemo pointer"))
        .collect();
    assert_eq!(
        heard,
        vec![
            "uidemo pointer kind=0 at 40,50 button=1".to_owned(),
            "uidemo pointer kind=1 at 10,50 button=1".to_owned(),
        ]
    );
}

/// API 1.6 added hover and leave on a canvas. A plugin built for API 1.6
/// or this API hears a hover (two moves before its pump are one hover, at
/// the later place) and the leave; built for API 1.5 it hears neither,
/// only the press it heard before: an older plugin may read an unknown
/// kind as a drag. (`rawbytes` registers its canvas with the bytes the
/// version it claims knows, and logs every event as it arrived.)
#[test]
fn a_canvas_hover_and_leave_reach_only_plugins_built_for_api_1_6() {
    use ac_plugin::abi::ui::UiEvent as AbiUiEvent;
    use ac_plugin_ui::{PointerEvent, PointerKind, UiInput};
    let v1_6 = ApiVersion::new(1, 6);
    for version in [ApiVersion::new(1, 5), v1_6, API_CURRENT] {
        let root = Root::new(&format!("raw-hover-{version}"));
        install_built_for(&root.0, "rawbytes", version);
        let mut api = FakeSession::default();
        let mut plugins = session(&[&root.0], Some(&["openac.rawbytes"]));
        plugins.start(&mut api);
        assert!(plugins.handle_line(&format!("/rawpaint {version}"), &mut api));
        plugins.pump(0.0, None, &mut api);
        assert_eq!(plugins.loaded_ids(), ["openac.rawbytes"], "{version}");
        let canvas = api.ui.canvases().next().unwrap().id;
        assert!(api.ui.canvases().next().unwrap().takes_input(), "{version}");
        let before = raw_handed(&api, "event").len();
        let mut pointer = |kind, x, button| {
            api.ui.input(UiInput::Pointer {
                canvas,
                event: PointerEvent {
                    kind,
                    x,
                    y: 50.0,
                    button,
                    modifiers: 0,
                    wheel_delta: 0,
                },
                place: None,
            });
        };
        pointer(PointerKind::Hover, 20.0, 0);
        pointer(PointerKind::Hover, 30.0, 0);
        pointer(PointerKind::Down, 30.0, 1);
        pointer(PointerKind::Up, 30.0, 1);
        pointer(PointerKind::Leave, 30.0, 0);
        plugins.pump(0.0, Some(1), &mut api);
        let heard: Vec<(u8, f32, u8)> = raw_handed(&api, "event")[before..]
            .iter()
            .filter_map(|bytes| match Event::from_bytes_at(bytes, version) {
                Ok(Event::Ui(AbiUiEvent::Pointer(p))) => Some((p.kind, p.x, p.button)),
                _ => None,
            })
            .collect();
        let mut expected = vec![(0, 30.0, 1), (1, 30.0, 1)];
        if v1_6.is_at_most(version) {
            expected.insert(0, (5, 30.0, 0));
            expected.push((6, 30.0, 0));
        }
        assert_eq!(heard, expected, "{version}");
        plugins.shutdown(&mut api);
    }
}

/// OpenAC hands a plugin's submit through the chat
/// pipeline inside the call, and the lines it writes reach the chat
/// subscribers there. Without re-entering the plugin, the submit is
/// carried out right after the call returns and the plugins hear its
/// lines before anything else; lines written while hearing them wait for
/// the next call, so a plugin answering its own lines cannot loop.
#[test]
fn a_plugins_submit_is_carried_out_and_heard_right_after_its_call() {
    let root = Root::new("hello-speaks");
    install(&root.0, "hello");
    let mut api = FakeSession {
        speaks: true,
        ..FakeSession::default()
    };
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);

    // The submit was spoken and heard within the one call that made it:
    // nothing is left for the session, no pass in between.
    assert!(plugins.handle_line("/hello say ping hello everyone", &mut api));
    assert!(plugins.take_submits().is_empty());
    assert_eq!(
        api.posts,
        ["hello heard #1: Horan says, \"ping hello everyone\""]
    );
    // The plugin's answer is a line too; it waits for the next call.
    assert_eq!(api.unheard.len(), 1);

    // A plugin's own post is heard right after the call that wrote it,
    // before the events queued behind it.
    api.unheard.clear();
    assert!(plugins.handle_line("/hello", &mut api));
    assert!(api.unheard.is_empty(), "heard at once: {:?}", api.unheard);
}

/// Hotkeys through a real plugin: registered with no window
/// they report unbound (OpenAC's headless registration); once a window
/// attaches and names its key map's chords, `ping` binds and `escape`, a
/// client chord, is refused; the window's report of a press reaches the
/// plugin; a rebind is stored as the player's override; unloading takes
/// them away.
#[test]
fn uidemo_hotkeys_bind_while_a_window_with_a_key_map_is_attached() {
    use ac_plugin::abi::keys::PluginKey;
    use ac_plugin_ui::UiInput;
    use ac_plugin_ui::hotkeys::Chord;
    let root = Root::new("hotkeys");
    install(&root.0, "uidemo");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    let said =
        |api: &FakeSession, line: &str| api.messages("openac.uidemo").iter().any(|m| m == line);
    assert!(said(
        &api,
        "uidemo hotkeys enable: ping bound=false key=0 escape bound=false"
    ));
    api.ui.set_window_attached(true);
    api.ui.input(UiInput::ClientChords(vec![Chord::key(
        PluginKey::Escape.code(),
    )]));
    assert!(plugins.handle_line("/uidemo hotkeys", &mut api));
    assert!(said(
        &api,
        "uidemo hotkeys now: ping bound=true key=16 escape bound=false"
    ));
    for id in ["ping", "escape"] {
        api.ui.input(UiInput::Hotkey {
            owner: "openac.uidemo".into(),
            id: id.into(),
        });
    }
    plugins.pump(0.0, None, &mut api);
    let presses: Vec<String> = api
        .messages("openac.uidemo")
        .into_iter()
        .filter(|m| m.starts_with("uidemo hotkey "))
        .collect();
    assert_eq!(
        presses,
        ["uidemo hotkey ping"],
        "the refused one never fires"
    );
    assert!(plugins.handle_line("/uidemo rebind", &mut api));
    assert!(said(
        &api,
        "uidemo hotkeys rebound: ping bound=true key=15 escape bound=false"
    ));
    assert!(api.ui.take_hotkey_overrides_changed());
    assert_eq!(
        api.ui.hotkeys().overrides().get("openac.uidemo:ping"),
        Some(&Chord {
            key: PluginKey::O.code(),
            ctrl: true,
            alt: false,
            shift: true,
        })
    );
    plugins.shutdown(&mut api);
    assert!(api.ui.hotkeys().bound().is_empty());
}

/// OpenAC `PluginCommandRegistryTests.DefinitionAliasesCompletionAndHelpAreSupported`
/// across two real plugins: `probe` reads the help list and the
/// definitions, and asks `hello` (through its callback) to complete a
/// partly typed `/hello`; a verb nobody holds completes to nothing, and a
/// plugin asking about its own verb is answered nothing.
#[test]
fn a_plugin_reads_the_help_list_and_another_plugins_completions() {
    let root = Root::new("completion");
    install(&root.0, "hello");
    install(&root.0, "probe");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], Some(&["openac.hello", "openac.probe"]));
    plugins.start(&mut api);
    let said =
        |api: &FakeSession, line: &str| api.messages("openac.probe").iter().any(|m| m == line);
    assert!(plugins.handle_line("/probe help", &mut api));
    assert!(
        said(
            &api,
            "probe help: \"/hello - Greets you (hello say <text>, hello ticks)\\n/probe - Logs the \
             facts a plugin reads\" [\"hello[]\", \"probe[]\"]"
        ),
        "{:?}",
        api.messages("openac.probe")
    );
    assert!(plugins.handle_line("/probe complete hello S", &mut api));
    assert!(said(
        &api,
        "probe complete hello S: [\"say (say text aloud)\", \"store\"]"
    ));
    assert!(plugins.handle_line("/probe complete HELLO", &mut api));
    assert!(said(
        &api,
        "probe complete HELLO: [\"classify (ask another plugin's loot classifier)\", \"filter\", \
         \"intercept\", \"say (say text aloud)\", \"store\", \"ticks\", \"unfilter\"]"
    ));
    assert!(plugins.handle_line("/probe complete nobody x", &mut api));
    assert!(said(&api, "probe complete nobody x: []"));
    assert!(plugins.handle_line("/probe complete probe c", &mut api));
    assert!(said(&api, "probe complete probe c: []"));
    plugins.shutdown(&mut api);
}

/// Input actions (a gap in OpenAC): a plugin that listens hears the
/// client's input actions as the window's key map fires them, by name;
/// none arrive while no window is attached, and none after it stops
/// listening or is unloaded.
#[test]
fn uidemo_hears_the_input_actions_it_listens_for() {
    use ac_plugin_ui::UiInput;
    let root = Root::new("actions");
    install(&root.0, "uidemo");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    let fire = |api: &mut FakeSession, action: &str, activation: &str| {
        api.ui.input(UiInput::InputAction {
            action: action.into(),
            activation: activation.into(),
        });
    };
    let heard = |api: &FakeSession| -> Vec<String> {
        api.messages("openac.uidemo")
            .into_iter()
            .filter(|m| m.starts_with("uidemo action"))
            .collect()
    };
    assert!(plugins.handle_line("/uidemo actions", &mut api));
    fire(&mut api, "MovementForward", "Press");
    plugins.pump(0.0, None, &mut api);
    assert_eq!(heard(&api), ["uidemo actions true (was false)"]);

    api.ui.set_window_attached(true);
    fire(&mut api, "MovementForward", "Press");
    fire(&mut api, "MovementForward", "Release");
    plugins.pump(0.0, None, &mut api);
    assert!(plugins.handle_line("/uidemo actions off", &mut api));
    fire(&mut api, "UseQuickSlot_1", "Press");
    plugins.pump(0.0, None, &mut api);
    assert_eq!(
        heard(&api),
        [
            "uidemo actions true (was false)",
            "uidemo action MovementForward Press",
            "uidemo action MovementForward Release",
            "uidemo actions false (was true)",
        ]
    );
    assert!(plugins.handle_line("/uidemo actions", &mut api));
    plugins.shutdown(&mut api);
    assert!(!api.ui.hears_input_actions("openac.uidemo"));
}

// --- Reloading while the session runs ---------------------------------------------------------
// OpenAC `tests/AcDream.Core.Tests/Plugins/PluginReloadTests.cs`.

fn reloaded(api: &FakeSession) -> Vec<String> {
    api.posts
        .iter()
        .filter(|p| p.starts_with("Reloaded"))
        .cloned()
        .collect()
}

fn enabled_count(api: &FakeSession) -> usize {
    api.messages("openac.hello")
        .iter()
        .filter(|m| m.starts_with("hello openac.hello enabled"))
        .count()
}

/// Rewrites a plugin's `.wasm` with the test build's bytes, as a rebuild
/// does (a fresh write time).
fn rewrite_wasm(folder: &Path, name: &str) {
    let bytes =
        std::fs::read(ac_plugin::fixtures::wasm_directory().join(format!("{name}.wasm"))).unwrap();
    std::fs::write(folder.join(format!("{name}.wasm")), bytes).unwrap();
}

// OpenAC ARunningPluginsFilesCanBeOverwrittenAndDeleted.
#[test]
fn a_running_plugins_files_can_be_overwritten_and_deleted() {
    let root = Root::new("reload-files");
    let folder = install(&root.0, "hello");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    rewrite_wasm(&folder, "hello");
    std::fs::remove_file(folder.join("hello.wasm")).unwrap();
    assert!(!folder.join("hello.wasm").exists());
    assert!(plugins.handle_line("/hello ticks", &mut api));
    assert_eq!(api.posts.last().unwrap(), "hello: 0 ticks");
    plugins.shutdown(&mut api);
}

// OpenAC ReloadCommandStartsAFreshCopyOnTheNextTickAndTheOldCopyLeavesMemory.
#[test]
fn the_reload_command_starts_a_fresh_copy_at_the_next_pump() {
    let root = Root::new("reload-command");
    install(&root.0, "hello");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    plugins.pump(0.045, None, &mut api);

    assert!(plugins.handle_line("/plugin reload openac.hello", &mut api));
    assert_eq!(enabled_count(&api), 1);

    plugins.pump(0.0, None, &mut api);

    assert_eq!(enabled_count(&api), 2);
    let disabled: Vec<String> = api
        .messages("openac.hello")
        .into_iter()
        .filter(|m| m.starts_with("hello disabled"))
        .collect();
    assert_eq!(disabled, ["hello disabled after 3 ticks"]);
    assert_eq!(reloaded(&api), ["Reloaded Hello 0.1.0."]);
    assert!(
        api.messages(ac_plugin::session::MANAGER_ID)
            .contains(&"Reloaded Hello 0.1.0.".to_owned())
    );
    assert_eq!(plugins.loaded_ids(), ["openac.hello"]);
    assert!(plugins.handle_line("/hello ticks", &mut api));
    assert_eq!(api.posts.last().unwrap(), "hello: 0 ticks");
    plugins.shutdown(&mut api);
}

// OpenAC ReloadAllReloadsEveryRunningPlugin.
#[test]
fn reload_all_reloads_every_running_plugin() {
    let root = Root::new("reload-all");
    install(&root.0, "hello");
    install(&root.0, "probe");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);

    assert!(plugins.handle_line("/plugin reload all", &mut api));
    plugins.pump(0.0, None, &mut api);

    assert_eq!(
        api.posts,
        ["Reloaded Hello 0.1.0.", "Reloaded Probe 0.1.0."]
    );
    assert_eq!(plugins.loaded_ids(), ["openac.hello", "openac.probe"]);
    plugins.shutdown(&mut api);
}

// OpenAC ReloadingAPluginThatIsNotRunningSaysSo.
#[test]
fn reloading_a_plugin_that_is_not_running_says_so() {
    let root = Root::new("reload-absent");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);

    assert!(plugins.handle_line("/plugin reload openac.absent", &mut api));
    assert!(plugins.handle_line("/plugin reload", &mut api));
    plugins.pump(0.0, None, &mut api);

    assert_eq!(
        api.posts,
        [
            "Usage: /plugin reload <plugin id>, or /plugin reload all",
            "No plugin 'openac.absent' is running in this client.",
        ]
    );
}

// OpenAC ANewCopyThisClientCannotRunLeavesTheRunningCopyAlone (both cases).
#[test]
fn a_new_copy_this_client_cannot_run_leaves_the_running_copy_alone() {
    for (from, to, expected) in [
        (
            r#""minHostVersion": "0.1.0""#,
            r#""minHostVersion": "9.0.0""#,
            "requires openAC 9.0.0 or newer (this is 0.1.20)",
        ),
        (
            r#""apiVersion": "1.21""#,
            r#""apiVersion": "99.0""#,
            "needs plugin API version 99.0",
        ),
    ] {
        let root = Root::new("reload-refused");
        let folder = install(&root.0, "hello");
        let mut api = FakeSession::default();
        let mut options = options(&[&root.0], None);
        options.host_version = HostVersion::new(0, 1, 20);
        let mut plugins = PluginSession::new(engine(), options);
        plugins.start(&mut api);
        edit_manifest(&folder, r#""version": "0.1.0""#, r#""version": "2.0.0""#);
        edit_manifest(&folder, from, to);

        plugins.request_reload("openac.hello");
        plugins.pump(0.0, None, &mut api);

        assert_eq!(api.posts.len(), 1, "{:?}", api.posts);
        let line = &api.posts[0];
        assert!(line.contains("Hello 2.0.0 was not loaded"), "{line}");
        assert!(line.contains(expected), "{line}");
        assert!(line.contains("The running copy stays."), "{line}");
        assert!(
            !api.messages("openac.hello")
                .iter()
                .any(|m| m.starts_with("hello disabled"))
        );
        assert_eq!(enabled_count(&api), 1);
        assert_eq!(plugins.loaded_ids(), ["openac.hello"]);
        plugins.shutdown(&mut api);
    }
}

#[test]
fn a_new_copy_naming_a_different_plugin_leaves_the_running_copy_alone() {
    let root = Root::new("reload-other-id");
    let folder = install(&root.0, "hello");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    edit_manifest(&folder, "\"openac.hello\"", "\"openac.other\"");

    plugins.request_reload("openac.hello");
    plugins.pump(0.0, None, &mut api);

    assert_eq!(
        api.posts,
        [
            "Hello 0.1.0 was not loaded: its new plugin.json names a different plugin \
             ('openac.other'); restart the client to load it. The running copy stays."
        ]
    );
    assert_eq!(plugins.loaded_ids(), ["openac.hello"]);
    plugins.shutdown(&mut api);
}

// OpenAC APluginStartedWhileTheCharacterIsInTheWorldHearsTheLogin.
#[test]
fn a_plugin_started_while_the_character_is_in_the_world_hears_the_login() {
    let root = Root::new("reload-login");
    install(&root.0, "probe");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    let logins = |api: &FakeSession| {
        api.messages("openac.probe")
            .iter()
            .filter(|m| m.starts_with("probe event: login complete"))
            .count()
    };
    assert_eq!(logins(&api), 0);

    api.in_world = true;
    plugins.request_reload("openac.probe");
    plugins.pump(0.0, None, &mut api);

    assert_eq!(logins(&api), 1);
    plugins.shutdown(&mut api);
}

// OpenAC ChangingTheEntryAssemblyReloadsThePluginOnceItsFolderIsQuiet.
#[test]
fn changing_the_code_reloads_the_plugin_once_its_folder_is_quiet() {
    let root = Root::new("reload-quiet");
    let folder = install(&root.0, "hello");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);

    rewrite_wasm(&folder, "hello");
    plugins.pump(0.0, None, &mut api);
    assert!(plugins.has_pending_file_change("openac.hello"));
    plugins.pump(0.5, None, &mut api);
    assert!(api.posts.is_empty());

    plugins.pump(0.5, None, &mut api);
    assert_eq!(api.posts, ["Reloaded Hello 0.1.0."]);
    assert!(!plugins.has_pending_file_change("openac.hello"));
    plugins.pump(2.0, None, &mut api);
    assert_eq!(api.posts, ["Reloaded Hello 0.1.0."]);
    plugins.shutdown(&mut api);
}

// OpenAC WritingThePlayersFilesNeitherMarksNorHoldsBackAReload.
#[test]
fn writing_the_players_files_neither_marks_nor_holds_back_a_reload() {
    let root = Root::new("reload-players");
    let folder = install(&root.0, "hello");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);

    let files = folder.join(ac_host::paths::PLUGIN_FILES_FOLDER_NAME);
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("plugin.json"), "{}").unwrap();
    std::fs::write(files.join("hello.wasm"), "not the plugin").unwrap();
    std::fs::write(folder.join("plugin.log"), "a line").unwrap();
    plugins.pump(0.3, None, &mut api);
    assert!(!plugins.has_pending_file_change("openac.hello"));

    edit_manifest(&folder, r#""version": "0.1.0""#, r#""version": "0.1.1""#);
    plugins.pump(0.3, None, &mut api);
    assert!(plugins.has_pending_file_change("openac.hello"));
    plugins.pump(0.6, None, &mut api);
    std::fs::write(files.join("state.json"), "{\"saved\":true}").unwrap();
    std::fs::write(folder.join("plugin.log"), "another line").unwrap();
    plugins.pump(0.5, None, &mut api);

    assert_eq!(api.posts, ["Reloaded Hello 0.1.1."]);
    plugins.shutdown(&mut api);
}

/// Hello's folder made to run misbehave's code, which refuses to start
/// with the setting `refuse` it is given as `openac.hello`.
fn refusing_hello(tag: &str) -> (Root, PathBuf, PluginSession, FakeSession) {
    let root = Root::new(tag);
    let folder = install(&root.0, "hello");
    rewrite_wasm(&folder, "misbehave");
    let declared = std::collections::BTreeMap::from([(
        "openac.hello".to_owned(),
        std::collections::BTreeMap::from([("refuse".to_owned(), "no profile".to_owned())]),
    )]);
    let mut options = options(&[&root.0], None);
    options.settings = PluginSessionSettings::from_map(&declared);
    let plugins = PluginSession::new(engine(), options);
    (root, folder, plugins, FakeSession::default())
}

// OpenAC ANewCopyThatFailsToStartIsOffUntilTheNextReload.
#[test]
fn a_new_copy_that_fails_to_start_is_off_until_the_next_reload() {
    let (_root, folder, mut plugins, mut api) = refusing_hello("reload-fails");
    plugins.start(&mut api);
    assert_eq!(plugins.loaded_ids(), ["openac.hello"]);

    edit_manifest(&folder, "\"hello.wasm\"", "\"misbehave.wasm\"");
    plugins.request_reload("openac.hello");
    plugins.pump(0.0, None, &mut api);
    assert_eq!(api.posts.len(), 1, "{:?}", api.posts);
    assert_eq!(
        api.posts[0],
        "Hello 0.1.0 failed to start (no profile). It is off until its files change again or \
         /plugin reload openac.hello."
    );
    assert!(plugins.loaded_ids().is_empty());
    assert_eq!(
        failed(&plugins.take_reports(), "openac.hello").as_deref(),
        Some("no profile")
    );

    edit_manifest(&folder, "\"misbehave.wasm\"", "\"hello.wasm\"");
    plugins.request_reload("openac.hello");
    plugins.pump(0.0, None, &mut api);
    assert_eq!(api.posts.last().unwrap(), "Reloaded Hello 0.1.0.");
    assert_eq!(plugins.loaded_ids(), ["openac.hello"]);
    plugins.shutdown(&mut api);
}

// OpenAC ANewCopyThatCannotBeLoadedLeavesTheRunningCopy.
#[test]
fn a_new_copy_that_cannot_be_loaded_leaves_the_running_copy() {
    let root = Root::new("reload-unloadable");
    let folder = install(&root.0, "hello");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);

    edit_manifest(&folder, r#""version": "0.1.0""#, r#""version": "2.0.0""#);
    edit_manifest(&folder, "\"hello.wasm\"", "\"missing.wasm\"");
    plugins.request_reload("openac.hello");
    plugins.pump(0.0, None, &mut api);
    assert_eq!(api.posts.len(), 1, "{:?}", api.posts);
    assert!(
        api.posts[0].contains("could not be loaded"),
        "{}",
        api.posts[0]
    );
    assert!(api.posts[0].ends_with("The running copy stays."));
    assert_eq!(plugins.loaded_ids(), ["openac.hello"]);

    edit_manifest(&folder, r#""version": "2.0.0""#, r#""version": "2.0.1""#);
    edit_manifest(&folder, "\"missing.wasm\"", "\"hello.wasm\"");
    plugins.request_reload("openac.hello");
    plugins.pump(0.0, None, &mut api);
    assert_eq!(api.posts.last().unwrap(), "Reloaded Hello 2.0.1.");
    assert_eq!(plugins.loaded_ids(), ["openac.hello"]);
    plugins.shutdown(&mut api);
}

// OpenAC APluginThatFailedAtStartupIsTriedAgain.
#[test]
fn a_plugin_that_failed_at_startup_is_tried_again_when_its_files_change() {
    let root = Root::new("reload-startup");
    let folder = install(&root.0, "hello");
    edit_manifest(&folder, "\"hello.wasm\"", "\"missing.wasm\"");
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    assert!(plugins.loaded_ids().is_empty());

    edit_manifest(&folder, "\"missing.wasm\"", "\"hello.wasm\"");
    plugins.pump(0.0, None, &mut api);
    assert!(plugins.has_pending_file_change("openac.hello"));
    plugins.pump(1.0, None, &mut api);
    assert_eq!(api.posts, ["Reloaded Hello 0.1.0."]);
    assert_eq!(plugins.loaded_ids(), ["openac.hello"]);
    plugins.shutdown(&mut api);
}

// OpenAC APluginWhoseManifestWasUnreadableAtStartupIsTriedAgainByName.
#[test]
fn a_plugin_whose_manifest_was_unreadable_at_startup_is_tried_again_by_name() {
    let root = Root::new("reload-unreadable");
    let folder = install(&root.0, "hello");
    let manifest = std::fs::read_to_string(folder.join("plugin.json")).unwrap();
    std::fs::write(folder.join("plugin.json"), "{ not json").unwrap();
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], Some(&["hello"]));
    plugins.start(&mut api);
    assert!(plugins.loaded_ids().is_empty());

    std::fs::write(
        folder.join("plugin.json"),
        manifest.replace("\"openac.hello\"", "\"hello\""),
    )
    .unwrap();
    assert!(plugins.handle_line("/plugin reload hello", &mut api));
    plugins.pump(0.0, None, &mut api);
    assert_eq!(api.posts, ["Reloaded Hello 0.1.0."]);
    plugins.shutdown(&mut api);
}

/// A plugin stopped by a fault is tried again when its code is
/// rebuilt, as a plugin that failed to start is.
#[test]
fn a_plugin_stopped_by_a_fault_is_tried_again_when_its_code_changes() {
    let (root, mut plugins, mut api) = misbehave_session("reload-fault", &[]);
    assert!(plugins.handle_line("/crash panic", &mut api));
    assert_eq!(plugins.loaded_ids(), ["openac.hello"]);

    rewrite_wasm(&root.0.join("misbehave"), "misbehave");
    plugins.pump(0.0, None, &mut api);
    plugins.pump(1.0, None, &mut api);
    assert_eq!(api.posts.last().unwrap(), "Reloaded Misbehave 0.1.0.");
    assert_eq!(plugins.loaded_ids(), ["openac.hello", "openac.misbehave"]);
    plugins.shutdown(&mut api);
}

// --- Time limits: slow calls warn, stuck calls stop ---

/// A call over the slow-call time (100 ms) finishes: the plugin keeps
/// running, the log warns (at most once a minute per plugin and entry call)
/// naming the call, its time and its imports, and chat says so once.
#[test]
fn a_slow_call_warns_and_goes_on() {
    let warnings = |api: &FakeSession| -> Vec<String> {
        api.logs
            .iter()
            .filter(|(id, level, _)| id == "openac.misbehave" && *level == LogLevel::Warn)
            .map(|(_, _, m)| m.clone())
            .collect()
    };
    let slow_posts = |api: &FakeSession| -> Vec<String> {
        api.posts
            .iter()
            .filter(|p| p.starts_with("[plugin] Misbehave was slow"))
            .cloned()
            .collect()
    };
    let (_root, mut plugins, mut api) = chat_misbehave("slow-warns", engine(), None);
    say_to(&mut plugins, &mut api, "slow");
    let took = plugins
        .last_call_time("openac.misbehave")
        .expect("still loaded");
    assert!(
        took > ac_plugin::SLOW_CALL && took < ac_plugin::CALL_DEADLINE,
        "{took:?}"
    );
    assert!(
        plugins
            .take_reports()
            .iter()
            .all(|r| !matches!(r, PluginReport::Failed { .. }))
    );
    assert_eq!(plugins.loaded_ids(), ["openac.misbehave"]);
    let logged = warnings(&api);
    assert_eq!(logged.len(), 1, "{logged:?}");
    let expected = format!(
        "plugin 'openac.misbehave' was slow in event chat line: {} ms (it keeps running; it is \
         stopped past 10 s not counting the client's disk); last imports: {SLOW_IMPORTS}",
        took.as_millis()
    );
    assert!(logged[0].starts_with(&expected), "{}", logged[0]);
    assert_eq!(
        slow_posts(&api),
        [format!(
            "[plugin] Misbehave was slow (event chat line, {} ms); it keeps running",
            took.as_millis()
        )]
    );

    // Again within the minute: neither the log nor chat repeats it.
    say_to(&mut plugins, &mut api, "slow");
    assert_eq!(warnings(&api).len(), 1);
    // A minute on, the log names it again; chat said it once.
    plugins.pump(
        ac_plugin::session::SLOW_CALL_LOG_INTERVAL_SECONDS,
        None,
        &mut api,
    );
    say_to(&mut plugins, &mut api, "slow");
    assert_eq!(warnings(&api).len(), 2);
    assert_eq!(slow_posts(&api).len(), 1);
    assert_eq!(plugins.loaded_ids(), ["openac.misbehave"]);
}

// --- Whose time an answer is: the plugin's that gave it ---

/// Two plugins of the suite on `engine`: `openac.suite` answers, and
/// `openac.asker` (the same module under another id) asks; the client's
/// clock runs (the suite works by it).
fn suite_pair(tag: &str, engine: Arc<PluginEngine>) -> (Root, PluginSession, FakeSession) {
    let (root, mut plugins, api) = suite_session(tag, engine, &["suite", "asker"]);
    assert_eq!(plugins.loaded_ids(), ["openac.suite", "openac.asker"]);
    plugins.take_reports();
    (root, plugins, api)
}

/// The suite installed once per verb, as `openac.<verb>` (the same module
/// under each id), and started in that order on `engine`; the client's
/// clock runs (the suite works by it).
fn suite_session(
    tag: &str,
    engine: Arc<PluginEngine>,
    verbs: &[&str],
) -> (Root, PluginSession, FakeSession) {
    let root = Root::new(tag);
    let suite = install(&root.0, "suite");
    for verb in verbs.iter().filter(|v| **v != "suite") {
        let copy = root.0.join(verb);
        std::fs::create_dir_all(&copy).unwrap();
        for file in ["plugin.json", "suite.wasm"] {
            std::fs::copy(suite.join(file), copy.join(file)).unwrap();
        }
        edit_manifest(&copy, "\"openac.suite\"", &format!("\"openac.{verb}\""));
        edit_manifest(&copy, "\"Suite\"", &format!("\"{verb}\""));
    }
    if !verbs.contains(&"suite") {
        std::fs::remove_dir_all(&suite).unwrap();
    }
    let ids: Vec<String> = verbs.iter().map(|v| format!("openac.{v}")).collect();
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let mut plugins = PluginSession::new(engine, options(&[&root.0], Some(&ids)));
    let mut api = FakeSession {
        clock: true,
        ..FakeSession::default()
    };
    plugins.start(&mut api);
    (root, plugins, api)
}

/// A slow answer warns the plugin that gave it, in its callback, and
/// never the plugin that asked: the asking call's clock stops while the
/// other plugin answers.
#[test]
fn a_slow_answer_warns_the_plugin_that_gave_it_not_the_one_that_asked() {
    let (_root, mut plugins, mut api) = suite_pair("slow-answer", engine());
    assert!(plugins.handle_line("/asker ask openac.suite/rules work:150", &mut api));
    assert_eq!(
        api.messages("openac.asker").last().unwrap(),
        "asker ask: Keep"
    );
    let asked = plugins.last_call_time("openac.asker").unwrap();
    assert!(asked < ac_plugin::SLOW_CALL, "{asked:?}");
    let answered = plugins.last_call_time("openac.suite").unwrap();
    assert!(answered > ac_plugin::SLOW_CALL, "{answered:?}");
    let warned: Vec<&str> = api
        .logs
        .iter()
        .filter(|(_, level, _)| *level == LogLevel::Warn)
        .map(|(id, _, _)| id.as_str())
        .collect();
    assert_eq!(warned, ["openac.suite"]);
    assert!(
        api.messages("openac.suite")
            .last()
            .unwrap()
            .starts_with("plugin 'openac.suite' was slow in callback loot classify: "),
        "{:?}",
        api.logs
    );
    let slow: Vec<&String> = api
        .posts
        .iter()
        .filter(|p| p.contains("was slow"))
        .collect();
    assert_eq!(slow.len(), 1, "{slow:?}");
    assert!(
        slow[0].starts_with("[plugin] Suite was slow (callback loot classify, "),
        "{slow:?}"
    );
    assert_eq!(plugins.loaded_ids(), ["openac.suite", "openac.asker"]);
}

/// A stuck answer is stopped at the answering plugin's own deadline and
/// unloads that plugin; the plugin that asked hears no answer and runs on.
#[test]
fn a_stuck_answer_stops_the_plugin_that_gave_it_not_the_one_that_asked() {
    let (_root, mut plugins, mut api) = suite_pair("stuck-answer", short_engine());
    assert!(plugins.handle_line("/asker ask openac.suite/rules loop", &mut api));
    assert_eq!(
        api.messages("openac.asker").last().unwrap(),
        "asker ask: none"
    );
    let reports = plugins.take_reports();
    assert_eq!(
        failed(&reports, "openac.suite").as_deref(),
        Some(
            "plugin 'openac.suite' stopped: ran for more than 1 s in one call (it looks stuck) \
             in callback loot classify; last imports: none"
        )
    );
    assert_eq!(failed(&reports, "openac.asker"), None);
    assert_eq!(plugins.loaded_ids(), ["openac.asker"]);
}

/// The time another plugin takes to answer is left out of the asking
/// call's deadline: the asker works 600 ms of its own around an answer
/// that takes 700 ms, longer together than the 1 s deadline, and neither
/// is stopped.
#[test]
fn an_answer_does_not_count_against_the_deadline_of_the_call_that_asked() {
    let (_root, mut plugins, mut api) = suite_pair("lent-time", short_engine());
    let started = std::time::Instant::now();
    assert!(plugins.handle_line("/asker ask openac.suite/rules work:700 300", &mut api));
    assert!(started.elapsed() > TEST_DEADLINE, "{:?}", started.elapsed());
    assert!(
        api.messages("openac.asker")
            .contains(&"asker ask: Keep".to_owned())
    );
    assert!(
        plugins
            .take_reports()
            .iter()
            .all(|r| !matches!(r, PluginReport::Failed { .. }))
    );
    assert_eq!(plugins.loaded_ids(), ["openac.suite", "openac.asker"]);
    let asked = plugins.last_call_time("openac.asker").unwrap();
    // The plugin times its 600 ms on the wall clock it reads from the
    // client, the host its call on the monotonic one; the two can differ by
    // a fraction of a millisecond (599.9 ms on a loaded runner), so a few
    // milliseconds of margin. The answer's 700 ms is still left out.
    assert!(
        asked >= std::time::Duration::from_millis(590) && asked < TEST_DEADLINE,
        "{asked:?}"
    );
}

// --- Plugin services: one plugin calls another and waits for its reply ---

/// Gives plugin `openac.<verb>` the order `/<verb> <order>`; the last line
/// it logged.
fn order(plugins: &mut PluginSession, api: &mut FakeSession, verb: &str, order: &str) -> String {
    assert!(plugins.handle_line(&format!("/{verb} {order}"), api));
    api.messages(&format!("openac.{verb}"))
        .last()
        .cloned()
        .unwrap_or_default()
}

/// How many times plugin `id` logged `line`.
fn logged(api: &FakeSession, id: &str, line: &str) -> usize {
    api.messages(id).iter().filter(|m| *m == line).count()
}

/// A service offered by one plugin is listed, called by another by its
/// scoped id (ignoring case) with the reply coming back, and heard of by
/// every plugin, its owner too; once withdrawn it is gone and heard gone.
#[test]
fn a_plugin_calls_another_plugins_service_and_gets_its_reply() {
    let (_root, mut plugins, mut api) = suite_pair("service-call", engine());
    let (p, a) = (&mut plugins, &mut api);
    assert_eq!(
        order(p, a, "suite", "offer echo"),
        "suite offer echo: Ok(1)"
    );
    assert_eq!(
        order(p, a, "asker", "list"),
        "asker list: openac.suite/echo (openac.suite, suite's echo)"
    );
    assert_eq!(
        order(p, a, "asker", "call OPENAC.SUITE/echo hi"),
        "asker call: Ok(suite heard openac.asker: hi)"
    );
    p.deliver(a);
    let offered = "heard service openac.suite/echo openac.suite true";
    assert_eq!(logged(a, "openac.asker", &format!("asker {offered}")), 1);
    assert_eq!(logged(a, "openac.suite", &format!("suite {offered}")), 1);

    assert_eq!(
        order(p, a, "suite", "withdraw echo"),
        "suite withdraw echo: true"
    );
    assert_eq!(
        order(p, a, "suite", "withdraw echo"),
        "suite withdraw echo: false"
    );
    assert_eq!(
        order(p, a, "asker", "call openac.suite/echo hi"),
        "asker call: Err(NotFound)"
    );
    assert_eq!(order(p, a, "asker", "list"), "asker list: ");
    p.deliver(a);
    assert_eq!(
        logged(
            a,
            "openac.asker",
            "asker heard service openac.suite/echo openac.suite false"
        ),
        1
    );
}

/// Every way a call goes unanswered says why, and every plugin keeps
/// running: no such service, the caller's own, the service refusing or
/// giving no answer, a request or reply over the limit, a call made while
/// answering one; and an offer under a bad or taken name is refused.
#[test]
fn a_service_call_says_why_it_got_no_reply() {
    let (_root, mut plugins, mut api) = suite_pair("service-errors", engine());
    let (p, a) = (&mut plugins, &mut api);
    assert_eq!(
        order(p, a, "suite", "offer echo"),
        "suite offer echo: Ok(1)"
    );
    assert_eq!(
        order(p, a, "asker", "offer mine"),
        "asker offer mine: Ok(2)"
    );
    for (call, expected) in [
        ("call openac.suite/nope x", "Err(NotFound)"),
        ("call openac.asker/mine x", "Err(SelfCall)"),
        ("call openac.suite/echo refuse", "Err(Refused(\"not now\"))"),
        (
            "call openac.suite/echo nothing",
            "Err(Refused(\"the service gave no answer\"))",
        ),
        ("call openac.suite/echo big", "Err(TooLarge(65536))"),
        ("call openac.suite/echo refuse-big", "Err(TooLarge(65536))"),
        ("call-big openac.suite/echo", "Err(TooLarge(65536))"),
        (
            "call openac.suite/echo nest:openac.asker/mine",
            "Ok(Err(Nested))",
        ),
    ] {
        assert_eq!(
            order(p, a, "asker", call),
            format!("asker call: {expected}"),
            "{call}"
        );
    }
    assert_eq!(
        order(p, a, "suite", "offer Echo"),
        "suite offer Echo: Err(InvalidName)"
    );
    assert_eq!(
        order(p, a, "suite", "offer echo"),
        "suite offer echo: Err(AlreadyRegistered)"
    );
    assert_eq!(
        order(p, a, "suite", "offer-long long 1024"),
        "suite offer long: Ok(3)"
    );
    assert_eq!(
        order(p, a, "suite", "offer-long longer 1025"),
        "suite offer longer: Err(DescriptionTooLarge(1024))"
    );
    assert!(p.take_reports().is_empty());
    assert_eq!(p.loaded_ids(), ["openac.suite", "openac.asker"]);
}

/// A service whose plugin panics while answering: the caller hears it
/// faulted and runs on; the owner is unloaded, and its service is gone
/// and heard gone.
#[test]
fn a_service_that_fails_while_answering_stops_its_plugin_not_the_caller() {
    let (_root, mut plugins, mut api) = suite_pair("service-fault", engine());
    let (p, a) = (&mut plugins, &mut api);
    order(p, a, "suite", "offer echo");
    // A chat line arrives while the asker's command runs, as the asker's own
    // chat posts do live: every plugin that hears chat, the failed owner
    // too, would hear it before the command's round ends.
    a.unheard.push(ChatLine {
        kind: 4,
        text: "a line".to_owned(),
        ..ChatLine::default()
    });
    assert_eq!(
        order(p, a, "asker", "call openac.suite/echo panic"),
        "asker call: Err(Faulted)"
    );
    // Neither that line nor its own services' withdrawal reaches the
    // failed owner: the report names what stopped it, once.
    p.deliver(a);
    let reports = p.take_reports();
    let faults: Vec<&PluginReport> = reports
        .iter()
        .filter(|r| matches!(r, PluginReport::Failed { .. }))
        .collect();
    assert_eq!(faults.len(), 1, "{faults:?}");
    let fault = failed(&reports, "openac.suite").unwrap();
    assert!(fault.contains("suite's service panicked"), "{fault}");
    assert_eq!(failed(&reports, "openac.asker"), None);
    assert_eq!(p.loaded_ids(), ["openac.asker"]);
    assert_eq!(
        order(p, a, "asker", "call openac.suite/echo hi"),
        "asker call: Err(NotFound)"
    );
    p.deliver(a);
    assert_eq!(
        logged(
            a,
            "openac.asker",
            "asker heard service openac.suite/echo openac.suite false"
        ),
        1
    );
}

/// The client calls a service for someone who is no plugin: the answer, the
/// refusals, the limits and a failure are those a plugin's call gets, and
/// the service reads who called.
#[test]
fn the_client_calls_a_service_as_a_plugin_does() {
    use ac_plugin::abi::services::{MAX_PAYLOAD, ServiceError as E};
    const CALLER: &str = "test.caller";
    let (_root, mut plugins, mut api) = suite_pair("service-host", engine());
    let (p, a) = (&mut plugins, &mut api);
    order(p, a, "suite", "offer echo");
    order(p, a, "asker", "offer mine");
    let listed: Vec<String> = p.services().into_iter().map(|s| s.id).collect();
    assert_eq!(listed, ["openac.asker/mine", "openac.suite/echo"]);
    let mut ask = |id: &str, request: &str| {
        p.call_service(CALLER, id, request.as_bytes().to_vec(), a)
            .map(|reply| String::from_utf8(reply).unwrap())
    };
    let echo = "OPENAC.SUITE/echo";
    assert_eq!(
        ask(echo, "hi").as_deref(),
        Ok("suite heard test.caller: hi")
    );
    assert_eq!(
        ask(echo, r#"{"op":"echo","n":1}"#).as_deref(),
        Ok(r#"{"caller":"test.caller","heard":{"op":"echo","n":1}}"#)
    );
    assert_eq!(ask("openac.suite/nope", "x"), Err(E::NotFound));
    assert_eq!(ask(echo, "refuse"), Err(E::Refused("not now".into())));
    assert_eq!(ask(echo, "big"), Err(E::TooLarge(65536)));
    assert_eq!(
        ask(echo, &"x".repeat(MAX_PAYLOAD + 1)),
        Err(E::TooLarge(65536))
    );
    // The answering plugin may ask no third one, as ever.
    assert_eq!(
        ask(echo, "nest:openac.asker/mine").as_deref(),
        Ok("Err(Nested)")
    );
    assert_eq!(ask(echo, "panic"), Err(E::Faulted));
    assert_eq!(ask(echo, "hi"), Err(E::NotFound));
    // Unloaded and reported by the time the call returned.
    assert_eq!(p.loaded_ids(), ["openac.asker"]);
    let fault = failed(&p.take_reports(), "openac.suite").unwrap();
    assert!(fault.contains("suite's service panicked"), "{fault}");
}

/// A service that never ends answering the client is stopped at its
/// deadline, like one that never ends answering a plugin.
#[test]
fn a_service_stuck_on_the_clients_call_is_stopped_at_its_deadline() {
    let (_root, mut plugins, mut api) = suite_pair("service-host-stuck", short_engine());
    let (p, a) = (&mut plugins, &mut api);
    order(p, a, "suite", "offer echo");
    let started = std::time::Instant::now();
    assert_eq!(
        p.call_service("test.caller", "openac.suite/echo", b"loop".to_vec(), a),
        Err(ac_plugin::abi::services::ServiceError::TimedOut)
    );
    // On a busy machine the watchdog's clock moves on by up to one step at
    // once, part of which may lie before the call.
    let took = started.elapsed();
    assert!(
        took + ac_plugin::watchdog::EPOCH_STEP_MAX >= TEST_DEADLINE,
        "{took:?}"
    );
    assert_eq!(p.loaded_ids(), ["openac.asker"]);
}

/// A plugin answering a callback the client asked, a chat filter or an
/// input interceptor, cannot call a service, as when answering another
/// plugin: the call is `Nested`, and both plugins keep running.
#[test]
fn a_chat_filter_or_interceptor_cannot_call_a_service() {
    let (_root, mut plugins, mut api) = suite_pair("service-in-callback", engine());
    let (p, a) = (&mut plugins, &mut api);
    order(p, a, "suite", "offer echo");
    assert_eq!(
        order(p, a, "asker", "filter openac.suite/echo"),
        "asker filter on: 1"
    );
    assert_eq!(
        order(p, a, "asker", "intercept openac.suite/echo"),
        "asker intercept on: Ok(1)"
    );
    let line = ChatLine {
        kind: 4,
        text: "a line".to_owned(),
        ..ChatLine::default()
    };
    assert!(!p.filter_chat(&line, a));
    assert_eq!(logged(a, "openac.asker", "asker filter: Err(Nested)"), 1);
    assert_eq!(
        p.intercept("hello", a),
        ac_plugin::abi::callback::InterceptDecision::Pass
    );
    assert_eq!(logged(a, "openac.asker", "asker intercept: Err(Nested)"), 1);
    assert!(p.take_reports().is_empty());
    assert_eq!(p.loaded_ids(), ["openac.suite", "openac.asker"]);
}

/// A plugin that fails answering is stopped at once: a second call in the
/// same entry finds no such service rather than reaching it again. When
/// that happens as a plugin starts, the failed plugin is unloaded before
/// the next one starts, which then finds none of its services.
#[test]
fn a_service_that_fails_as_another_plugin_starts_goes_before_the_next_starts() {
    let (_root, mut plugins, mut api) = suite_session(
        "service-fault-at-start",
        engine(),
        &["offerer", "starter", "suite"],
    );
    assert_eq!(
        api.messages("openac.starter").first().map(String::as_str),
        Some("starter start: Err(Faulted) Err(NotFound)")
    );
    let reports = plugins.take_reports();
    let fault = failed(&reports, "openac.offerer").unwrap();
    assert!(fault.contains("suite's service panicked"), "{fault}");
    assert_eq!(failed(&reports, "openac.starter"), None);
    assert_eq!(plugins.loaded_ids(), ["openac.starter", "openac.suite"]);
    assert_eq!(
        order(&mut plugins, &mut api, "suite", "list"),
        "suite list: "
    );
}

/// A plugin that fails answering while another stops (the session shuts
/// down, and the last plugin's disable calls the first one's service) is
/// reported and logged with what stopped it, as at any other time, rather
/// than dropped silently.
#[test]
fn a_service_that_fails_as_another_plugin_stops_is_reported() {
    let (_root, mut plugins, mut api) =
        suite_session("service-fault-at-stop", engine(), &["offerer", "stopper"]);
    assert_eq!(plugins.loaded_ids(), ["openac.offerer", "openac.stopper"]);
    plugins.take_reports();
    plugins.shutdown(&mut api);
    assert_eq!(
        api.messages("openac.stopper").last().map(String::as_str),
        Some("stopper stop: Err(Faulted)")
    );
    let reports = plugins.take_reports();
    let fault = failed(&reports, "openac.offerer").unwrap();
    assert!(
        fault.starts_with("plugin 'openac.offerer' stopped: panicked: ")
            && fault.contains("suite's service panicked"),
        "{fault}"
    );
    assert_eq!(failed(&reports, "openac.stopper"), None);
    assert!(
        api.logs
            .iter()
            .any(|(id, level, line)| id == "openac.offerer"
                && *level == LogLevel::Error
                && *line == fault),
        "{:?}",
        api.logs
    );
    assert!(plugins.loaded_ids().is_empty());
}

/// A module that says it was built for an older API version but imports a
/// function a later one added is refused at load, even with a layout
/// section that matches: the plugin would never hear the events that go
/// with it. `suite` imports plugin services (API 1.7), the status
/// board's subscriptions (API 1.8), every enchantment on the character
/// (API 1.10), a tell to an object by its id (API 1.15) and opening a
/// trade and reading the open question (API 1.16).
#[test]
fn an_import_newer_than_the_plugins_api_version_is_refused() {
    let error = forged_suite_error("service-forged-1-6", ApiVersion::new(1, 6));
    assert!(
        error.contains("(the plugin was built for API 1.6)"),
        "{error}"
    );
    let error = forged_suite_error("status-forged-1-7", ApiVersion::new(1, 7));
    assert!(
        error.contains("which API 1.8 added (the plugin was built for API 1.7)"),
        "{error}"
    );
    // The first newer import the module lists is named: since `suite`
    // calls API 1.16's and 1.18's, that may be one of those.
    let error = forged_suite_error("enchantments-forged-1-9", ApiVersion::new(1, 9));
    assert!(
        error.contains(
            "imports openac.character_all_enchantments, which API 1.10 added (the plugin was \
             built for API 1.9)"
        ) || error.contains("which API 1.18 added (the plugin was built for API 1.9)"),
        "{error}"
    );
    let error = forged_suite_error("tell-forged-1-14", ApiVersion::new(1, 14));
    assert!(
        error.contains(
            "imports openac.chat_tell_object, which API 1.15 added (the plugin was built for \
             API 1.14)"
        ) || error.contains("which API 1.16 added (the plugin was built for API 1.14)")
            || error.contains("which API 1.18 added (the plugin was built for API 1.14)"),
        "{error}"
    );
    let error = forged_suite_error("trade-open-forged-1-15", ApiVersion::new(1, 15));
    assert!(
        error.contains("which API 1.16 added (the plugin was built for API 1.15)")
            || error.contains("which API 1.18 added (the plugin was built for API 1.15)"),
        "{error}"
    );
    let error = forged_suite_error("advance-ranks-forged-1-17", ApiVersion::new(1, 17));
    assert!(
        error.contains("which API 1.18 added (the plugin was built for API 1.17)"),
        "{error}"
    );
}

/// Why `suite` failed to load claiming API `version`, with that version's
/// core and every import this client has at its `version` shape.
fn forged_suite_error(tag: &str, version: ApiVersion) -> String {
    let root = Root::new(tag);
    let folder = install(&root.0, "suite");
    edit_manifest(
        &folder,
        &format!(r#""apiVersion": "{API_CURRENT}""#),
        &format!(r#""apiVersion": "{version}""#),
    );
    let mut forged = core_shape(version).to_le_bytes().to_vec();
    for import in Import::ALL {
        forged.extend_from_slice(&import_key(import.name()).to_le_bytes());
        forged.extend_from_slice(&import.shape_at(version).to_le_bytes());
    }
    let wasm = folder.join("suite.wasm");
    let built = std::fs::read(&wasm).unwrap();
    let api_bytes = version.to_string();
    let built = with_custom_section(&built, "openac.api", Some(api_bytes.as_bytes()));
    let built = with_custom_section(&built, LAYOUT_SECTION, Some(&forged));
    std::fs::write(&wasm, built).unwrap();
    let mut api = FakeSession::default();
    let mut plugins = session(&[&root.0], None);
    plugins.start(&mut api);
    let error = failed(&plugins.take_reports(), "openac.suite").unwrap();
    assert!(plugins.loaded_ids().is_empty());
    error
}

/// A service that never answers is stopped at its plugin's own deadline,
/// in its callback; the caller hears it timed out and runs on.
#[test]
fn a_stuck_service_stops_its_plugin_not_the_caller() {
    let (_root, mut plugins, mut api) = suite_pair("service-stuck", short_engine());
    let (p, a) = (&mut plugins, &mut api);
    order(p, a, "suite", "offer echo");
    assert_eq!(
        order(p, a, "asker", "call openac.suite/echo loop"),
        "asker call: Err(TimedOut)"
    );
    let reports = p.take_reports();
    assert_eq!(
        failed(&reports, "openac.suite").as_deref(),
        Some(
            "plugin 'openac.suite' stopped: ran for more than 1 s in one call (it looks stuck) \
             in callback service request; last imports: none"
        )
    );
    assert_eq!(failed(&reports, "openac.asker"), None);
    assert_eq!(p.loaded_ids(), ["openac.asker"]);
}

/// One entry call lends other plugins at most one call deadline in all:
/// a caller calling a fast service in a loop (10 ms an answer, each under
/// every limit) is answered `OutOfTime` once its answers add up to the 1 s
/// deadline, without the service being asked again, so the loop ends and the
/// session goes on. Neither plugin is stopped, and the next entry call may
/// call again.
#[test]
fn a_call_lends_other_plugins_at_most_one_deadline_in_all() {
    let (_root, mut plugins, mut api) = suite_pair("service-ceiling", short_engine());
    let (p, a) = (&mut plugins, &mut api);
    order(p, a, "suite", "offer echo");
    let started = std::time::Instant::now();
    let line = order(p, a, "asker", "call-until openac.suite/echo work:10 300");
    let elapsed = started.elapsed();
    let calls: u32 = line
        .strip_prefix("asker call-until: ")
        .and_then(|rest| rest.strip_suffix(" calls, Err(OutOfTime)"))
        .and_then(|calls| calls.parse().ok())
        .unwrap_or_else(|| panic!("{line}"));
    // At 10 ms an answer the deadline holds about a hundred.
    assert!(calls > 1 && calls < 300, "{calls}");
    assert!(elapsed < 3 * TEST_DEADLINE, "{elapsed:?}");
    assert!(p.take_reports().is_empty());
    assert_eq!(p.loaded_ids(), ["openac.suite", "openac.asker"]);
    assert_eq!(
        order(p, a, "asker", "call openac.suite/echo work:10"),
        "asker call: Ok(done)"
    );
}

/// A plugin that starts hears every service already offered, once: a
/// reloaded caller hears the offer again as it starts, and nothing more
/// with the next events. A reloaded owner's service goes with the old
/// copy.
#[test]
fn a_plugin_that_starts_hears_every_service_already_offered() {
    let (_root, mut plugins, mut api) = suite_pair("service-replay", engine());
    let (p, a) = (&mut plugins, &mut api);
    order(p, a, "suite", "offer echo");
    p.deliver(a);
    let offered = "asker heard service openac.suite/echo openac.suite true";
    assert_eq!(logged(a, "openac.asker", offered), 1);
    p.request_reload("openac.asker");
    p.pump(0.0, None, a);
    assert_eq!(p.loaded_ids(), ["openac.suite", "openac.asker"]);
    assert_eq!(logged(a, "openac.asker", offered), 2);
    p.deliver(a);
    assert_eq!(logged(a, "openac.asker", offered), 2);

    p.request_reload("openac.suite");
    p.pump(0.0, None, a);
    p.deliver(a);
    assert_eq!(
        logged(
            a,
            "openac.asker",
            "asker heard service openac.suite/echo openac.suite false"
        ),
        1
    );
    assert_eq!(
        order(p, a, "asker", "call openac.suite/echo hi"),
        "asker call: Err(NotFound)"
    );
}

// --- The compile cache (`ac_plugin::ModuleCache`) ---

/// The names in a module cache, sorted.
fn cache_files(cache: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(cache)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// The first load compiles and writes the cache files; the next engine
/// (the next start) loads the machine code from them and the plugin runs.
#[test]
fn a_compiled_plugin_is_kept_on_disk_and_loaded_from_there() {
    let root = Root::new("module-cache-hit");
    install(&root.0, "hello");
    let cache = root.0.join("cache");
    let wasm = root.0.join("hello").join("hello.wasm");
    let bytes = std::fs::read(&wasm).unwrap();

    let first = PluginEngine::with_module_cache(cache.clone());
    let index = first.module_cache().unwrap().index_path_of(&bytes);
    assert!(!index.exists());
    assert_eq!(first.module_cache().unwrap().code_path_of(&bytes), None);
    // What a client before the index files kept, under its name for this
    // module.
    std::fs::create_dir_all(&cache).unwrap();
    let old = index.with_extension("cwasm");
    std::fs::write(&old, b"OACPMOD1").unwrap();
    first.module(&wasm).unwrap();
    assert_eq!(first.module_cache_hits(), 0, "a miss compiles");
    let code = first.module_cache().unwrap().code_path_of(&bytes).unwrap();
    assert!(index.exists() && code.exists());
    assert!(!old.exists(), "the old file has no reader left");
    let mut kept: Vec<PathBuf> = [&index, &code, &index.with_extension("lock")]
        .map(|path| PathBuf::from(path.file_name().unwrap()))
        .into();
    kept.sort();
    assert_eq!(
        cache_files(&cache)
            .iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>(),
        kept
    );

    let second = Arc::new(PluginEngine::with_module_cache(cache));
    let mut plugins = PluginSession::new(Arc::clone(&second), options(&[&root.0], None));
    let mut api = FakeSession::default();
    plugins.start(&mut api);
    assert_eq!(second.module_cache_hits(), 1, "a hit loads");
    assert_eq!(plugins.loaded_ids(), ["openac.hello"]);
    // The running plugin's code is the file, not a copy of it.
    #[cfg(target_os = "linux")]
    {
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let code = code.to_str().unwrap();
        assert!(
            maps.lines()
                .any(|line| line.ends_with(code) && line.contains(" r-xp ")),
            "{code} is not mapped to run"
        );
    }
    plugins.pump(0.015, None, &mut api);
    assert!(plugins.handle_line("/hello ticks", &mut api));
    assert_eq!(api.posts.last().unwrap(), "hello: 1 ticks");
    plugins.shutdown(&mut api);
}

/// A damaged cache file, or an index of another module, is ignored: the
/// plugin is compiled again and the file rewritten.
#[test]
fn a_damaged_cache_file_is_ignored_and_rebuilt() {
    let root = Root::new("module-cache-damaged");
    install(&root.0, "hello");
    install(&root.0, "probe");
    let cache = root.0.join("cache");
    let hello = root.0.join("hello").join("hello.wasm");
    let probe = root.0.join("probe").join("probe.wasm");
    let bytes = std::fs::read(&hello).unwrap();
    // Each load is a new engine, dropped with its modules: Windows refuses
    // to change a file that is mapped.
    let load = |wasm: &Path| {
        let engine = PluginEngine::with_module_cache(cache.clone());
        let module = engine.module(wasm).unwrap();
        (engine.module_cache_hits(), module.imports().len())
    };
    assert_eq!(load(&hello).0, 0);
    assert_eq!(load(&probe).0, 0);
    let engine = PluginEngine::with_module_cache(cache.clone());
    let disk = engine.module_cache().unwrap();
    let index = disk.index_path_of(&bytes);
    let code = disk.code_path_of(&bytes).unwrap();
    let probe_index = disk.index_path_of(&std::fs::read(&probe).unwrap());
    let good = std::fs::read(&code).unwrap();
    let imports = PluginEngine::new().module(&hello).unwrap().imports().len();

    // One byte of the machine code changed, then the file cut short, then
    // gone (a crash between two writes, or a cleaned folder).
    let mut damaged = good.clone();
    let last = damaged.len() - 1;
    damaged[last] ^= 0xFF;
    for content in [Some(&damaged[..]), Some(&good[..good.len() / 2]), None] {
        match content {
            Some(content) => std::fs::write(&code, content).unwrap(),
            None => std::fs::remove_file(&code).unwrap(),
        }
        assert_eq!(load(&hello), (0, imports), "the damaged file is not loaded");
        let now = disk.code_path_of(&bytes).unwrap();
        assert_ne!(
            std::fs::read(&now).unwrap(),
            damaged,
            "the damaged file is not kept"
        );
        assert_eq!(load(&hello), (1, imports), "the new one is loaded");
    }

    // Another module's index under this module's name, then one cut short.
    for content in [std::fs::read(&probe_index).unwrap(), b"OACPMOD2".to_vec()] {
        std::fs::write(&index, content).unwrap();
        assert_eq!(load(&hello), (0, imports), "hello's own module, compiled");
        assert_eq!(load(&hello), (1, imports));
    }
    assert!(
        cache_files(&cache)
            .iter()
            .all(|name| !name.ends_with("tmp")),
        "no temporary file stays"
    );
}

/// Clients starting together want the same plugin from one cache while
/// others already run it: one compiles it, each gets a working module, the
/// file those run from keeps its content, and the next start hits.
#[test]
fn engines_racing_for_one_cache_all_get_the_module() {
    let root = Root::new("module-cache-race");
    install(&root.0, "hello");
    let cache = root.0.join("cache");
    let wasm = root.0.join("hello").join("hello.wasm");
    let bytes = std::fs::read(&wasm).unwrap();
    let running = PluginEngine::with_module_cache(cache.clone());
    let module = running.module(&wasm).unwrap();
    let disk = running.module_cache().unwrap();
    let code = disk.code_path_of(&bytes).unwrap();
    let before = std::fs::read(&code).unwrap();
    // The index is gone, so the others compile while the code is mapped.
    std::fs::remove_file(disk.index_path_of(&bytes)).unwrap();

    let compiled = std::sync::atomic::AtomicU64::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let engine = PluginEngine::with_module_cache(cache.clone());
                let loaded = engine.module(&wasm).unwrap();
                assert_eq!(loaded.imports().len(), module.imports().len());
                compiled.fetch_add(
                    engine.modules_compiled_here(),
                    std::sync::atomic::Ordering::Relaxed,
                );
            });
        }
    });

    assert_eq!(compiled.into_inner(), 1, "one compiles, the others wait");
    assert_eq!(std::fs::read(&code).unwrap(), before);
    let next = PluginEngine::with_module_cache(cache.clone());
    next.module(&wasm).unwrap();
    assert_eq!(next.module_cache_hits(), 1);
    assert!(
        cache_files(&cache)
            .iter()
            .all(|name| !name.ends_with("tmp")),
        "no temporary file stays"
    );
}

/// What the compiling child of the tests below is to do; unset in an
/// ordinary run.
const COMPILE_CHILD: &str = "OPENAC_TEST_COMPILE_CHILD";

/// Runs in a process of its own ([`child_compiler`]).
#[test]
fn compile_child() {
    let Some(what) = std::env::var_os(COMPILE_CHILD) else {
        return;
    };
    let path = |name: &str| PathBuf::from(std::env::var_os(name).unwrap());
    match what.to_str().unwrap() {
        "compile" => PluginEngine::compile_to_cache(
            &path("OPENAC_TEST_COMPILE_WASM"),
            path("OPENAC_TEST_COMPILE_CACHE"),
        )
        .unwrap(),
        "hang" => std::thread::sleep(Duration::from_secs(60)),
        // Says it is done and has done nothing.
        "nothing" => {}
        "slow" => {
            std::thread::sleep(Duration::from_secs(1));
            PluginEngine::compile_to_cache(
                &path("OPENAC_TEST_COMPILE_WASM"),
                path("OPENAC_TEST_COMPILE_CACHE"),
            )
            .unwrap();
        }
        // Fails half-way through writing a file.
        "half" => {
            let name = format!("half.{}-0.tmp", std::process::id());
            std::fs::write(path("OPENAC_TEST_COMPILE_CACHE").join(name), b"half").unwrap();
            panic!("a compiler that fails");
        }
        "environment" => {
            let names: Vec<String> = std::env::vars_os()
                .map(|(name, _)| name.into_string().unwrap())
                .collect();
            let list = path("OPENAC_TEST_COMPILE_CACHE").join("environment");
            std::fs::write(list, names.join("\n")).unwrap();
        }
        // Hangs, as a compiler of the client below does: a lock file says
        // how long it lives.
        "stay" => {
            ac_plugin::compile_once::end_with_input(Duration::from_secs(600)).unwrap();
            let alive = path("OPENAC_TEST_COMPILE_CACHE").join("alive");
            let alive = std::fs::File::create(alive).unwrap();
            alive.try_lock().unwrap();
            std::thread::sleep(Duration::from_secs(120));
        }
        "limited" => {
            ac_plugin::compile_once::end_with_input(Duration::from_millis(200)).unwrap();
            std::thread::sleep(Duration::from_secs(120));
        }
        // A client whose compiler is this program doing something else.
        client @ ("client of environment" | "client of stay") => {
            let compiler: ac_plugin::CompilerCommand = if client.ends_with("stay") {
                |wasm, cache| child_compiler("stay", wasm, cache)
            } else {
                |wasm, cache| child_compiler("environment", wasm, cache)
            };
            PluginEngine::with_module_cache(path("OPENAC_TEST_COMPILE_CACHE"))
                .with_compiler(compiler)
                .module_within(&path("OPENAC_TEST_COMPILE_WASM"), Duration::from_secs(600))
                .unwrap();
        }
        _ => panic!("a compiler that fails"),
    }
}

/// This test program as the compiler, doing `what`.
fn child_compiler(what: &str, wasm: &Path, cache: &Path) -> std::io::Result<std::process::Command> {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command
        .args(["compile_child", "--exact", "--test-threads=1"])
        .env(COMPILE_CHILD, what)
        .env("OPENAC_TEST_COMPILE_WASM", wasm)
        .env("OPENAC_TEST_COMPILE_CACHE", cache);
    Ok(command)
}

/// A plugin the cache lacks is compiled by a process of its own; this one
/// only loads the files. The plugin that comes of it runs.
#[test]
fn a_plugin_is_compiled_by_a_process_of_its_own() {
    let root = Root::new("module-cache-child");
    install(&root.0, "hello");
    let cache = root.0.join("cache");
    let engine = Arc::new(
        PluginEngine::with_module_cache(cache)
            .with_compiler(|wasm, cache| child_compiler("compile", wasm, cache)),
    );
    let mut plugins = PluginSession::new(Arc::clone(&engine), options(&[&root.0], None));
    let mut api = FakeSession::default();
    plugins.start(&mut api);
    assert_eq!(plugins.loaded_ids(), ["openac.hello"]);
    assert_eq!(engine.modules_compiled_here(), 0);
    assert_eq!(engine.module_cache_hits(), 0, "it was not there before");
    plugins.shutdown(&mut api);
}

/// Whatever becomes of the compiling process, the client gets its module,
/// compiled in its own process; one that hangs is waited for only once.
#[test]
fn a_compiler_that_fails_is_done_without() {
    let root = Root::new("module-cache-child-fails");
    install(&root.0, "hello");
    install(&root.0, "probe");
    let hello = root.0.join("hello").join("hello.wasm");
    let probe = root.0.join("probe").join("probe.wasm");
    let compilers: [ac_plugin::CompilerCommand; 4] = [
        |_, _| Err(std::io::ErrorKind::NotFound.into()),
        |_, _| Ok(std::process::Command::new("no-such-program-anywhere")),
        |wasm, cache| child_compiler("fail", wasm, cache),
        |wasm, cache| child_compiler("nothing", wasm, cache),
    ];
    for (index, compiler) in compilers.into_iter().enumerate() {
        let cache = root.0.join(format!("cache-{index}"));
        let engine = PluginEngine::with_module_cache(cache.clone()).with_compiler(compiler);
        engine.module(&hello).unwrap();
        assert_eq!(engine.modules_compiled_here(), 1, "compiler {index}");
        let next = PluginEngine::with_module_cache(cache);
        next.module(&hello).unwrap();
        assert_eq!(next.module_cache_hits(), 1, "compiler {index}");
    }

    let engine = PluginEngine::with_module_cache(root.0.join("cache-hang"))
        .with_compiler(|wasm, cache| child_compiler("hang", wasm, cache));
    engine
        .module_within(&hello, Duration::from_millis(200))
        .unwrap();
    // This one would wait for the child's whole minute.
    let started = std::time::Instant::now();
    engine
        .module_within(&probe, Duration::from_secs(600))
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(50));
    assert_eq!(engine.modules_compiled_here(), 2);
}

/// The compiling process hears of nothing in the client's environment that
/// it does not need, whatever it is called.
#[test]
fn a_compiler_gets_none_of_the_clients_secrets() {
    let root = Root::new("module-cache-environment");
    install(&root.0, "hello");
    let wasm = root.0.join("hello").join("hello.wasm");
    let cache = root.0.join("cache");
    let output = child_compiler("client of environment", &wasm, &cache)
        .unwrap()
        .env("OPENAC_PASSWORD", "secret")
        .env("ANY_NAME_AT_ALL", "secret")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let names = std::fs::read_to_string(cache.join("environment")).unwrap();
    let unexpected: Vec<&str> = names
        .lines()
        // Set by the test; needed to start; made by the system itself.
        .filter(|name| {
            !(*name == COMPILE_CHILD
                || *name == "OPENAC_TEST_COMPILE_WASM"
                || *name == "OPENAC_TEST_COMPILE_CACHE"
                || name.eq_ignore_ascii_case("SystemRoot")
                || *name == "LD_LIBRARY_PATH"
                || name.starts_with('=')
                || name.starts_with("__CF"))
        })
        .collect();
    assert!(names.contains(COMPILE_CHILD), "{names}");
    assert!(unexpected.is_empty(), "{unexpected:?}");
}

/// A client that is killed takes its compiling process with it.
#[test]
fn a_compiler_does_not_outlive_its_client() {
    let root = Root::new("module-cache-orphan");
    install(&root.0, "hello");
    let wasm = root.0.join("hello").join("hello.wasm");
    let cache = root.0.join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    let mut client = child_compiler("client of stay", &wasm, &cache)
        .unwrap()
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Whether the compiler holds its lock file.
    let alive = || {
        std::fs::File::open(cache.join("alive"))
            .is_ok_and(|file| matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
    };
    let within = |limit: Duration, what: &dyn Fn() -> bool| {
        let started = std::time::Instant::now();
        while !what() {
            if started.elapsed() > limit {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        true
    };
    let started = within(Duration::from_secs(30), &alive);
    std::thread::sleep(Duration::from_millis(500));
    let stays = alive();
    client.kill().unwrap();
    client.wait().unwrap();
    assert!(started, "the compiler runs");
    assert!(stays, "it runs on while its client does");
    assert!(within(Duration::from_secs(30), &|| !alive()), "it is gone");
}

/// One whose client neither ends nor stops it ends by itself.
#[test]
fn a_compiler_ends_at_its_own_limit() {
    let mut compiler = child_compiler("limited", Path::new(""), Path::new(""))
        .unwrap()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Waiting for the process would close its input.
    let input = compiler.stdin.take();
    let started = std::time::Instant::now();
    let status = compiler.wait().unwrap();
    assert!(started.elapsed() < Duration::from_secs(60));
    assert_eq!(status.code(), Some(1));
    drop(input);
}

/// What a compiling process left half-written goes with it, and what an
/// earlier one left goes at the next start.
#[test]
fn half_written_files_do_not_stay() {
    let root = Root::new("module-cache-leftovers");
    install(&root.0, "hello");
    let wasm = root.0.join("hello").join("hello.wasm");
    let cache = root.0.join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    let old = std::fs::File::create(cache.join("older.1-0.tmp")).unwrap();
    old.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
    drop(old);
    let temporary = || {
        let mut names = cache_files(&cache);
        names.retain(|name| name.ends_with(".tmp"));
        names
    };
    let engine = PluginEngine::with_module_cache(cache.clone())
        .with_compiler(|wasm, cache| child_compiler("half", wasm, cache));
    assert!(temporary().is_empty(), "{:?}", temporary());
    engine.module(&wasm).unwrap();
    assert_eq!(engine.modules_compiled_here(), 1);
    assert!(temporary().is_empty(), "{:?}", temporary());
}

/// Plugins reloaded together share one wait: when it is over the session
/// goes on, and each later pump reloads one more without waiting.
#[test]
fn plugins_reloaded_together_wait_no_longer_than_one() {
    let root = Root::new("module-cache-reload-wait");
    let names = ["hello", "probe", "suite", "uidemo"];
    let cache = root.0.join("cache");
    for name in names {
        install(&root.0, name);
        let wasm = root.0.join(name).join(format!("{name}.wasm"));
        PluginEngine::compile_to_cache(&wasm, cache.clone()).unwrap();
    }
    let engine = Arc::new(
        PluginEngine::with_module_cache(cache)
            .with_compiler(|wasm, cache| child_compiler("slow", wasm, cache)),
    );
    let mut plugins = PluginSession::new(Arc::clone(&engine), options(&[&root.0], None))
        .with_reload_wait(Duration::from_millis(1500));
    let mut api = FakeSession::default();
    plugins.start(&mut api);
    assert_eq!(plugins.loaded_ids().len(), names.len());
    assert_eq!(engine.module_cache_hits(), names.len() as u64);

    // An update of each: the same plugin with one more custom section.
    for name in names {
        let wasm = root.0.join(name).join(format!("{name}.wasm"));
        let mut bytes = std::fs::read(&wasm).unwrap();
        bytes.extend_from_slice(&[0, 2, 1, b'x']);
        std::fs::write(&wasm, bytes).unwrap();
    }
    let reloaded = |api: &FakeSession| {
        api.posts
            .iter()
            .filter(|line| line.starts_with("Reloaded "))
            .count()
    };
    plugins.request_reload("all");
    plugins.pump(0.0, None, &mut api);
    // Each compiler takes over a second: there is time for one.
    let mut done = reloaded(&api);
    assert!((1..=2).contains(&done), "{:?}", api.posts);
    while done < names.len() {
        let before = engine.modules_compiled_here();
        plugins.pump(0.0, None, &mut api);
        assert_eq!(engine.modules_compiled_here(), before + 1, "it waits again");
        done += 1;
        assert_eq!(reloaded(&api), done, "{:?}", api.posts);
    }
    plugins.pump(0.0, None, &mut api);
    assert_eq!(reloaded(&api), names.len());
    assert_eq!(plugins.loaded_ids().len(), names.len());
    plugins.shutdown(&mut api);
}

/// While another client holds a module's lock, one that wants the module
/// takes it as soon as its files are there, and compiles it itself when
/// they do not come in time.
#[test]
fn a_waiting_client_takes_the_others_module_or_stops_waiting() {
    let root = Root::new("module-cache-wait");
    install(&root.0, "hello");
    let wasm = root.0.join("hello").join("hello.wasm");
    let bytes = std::fs::read(&wasm).unwrap();
    let hold = |engine: &PluginEngine| {
        let index = engine.module_cache().unwrap().index_path_of(&bytes);
        std::fs::create_dir_all(index.parent().unwrap()).unwrap();
        let lock = std::fs::File::create(index.with_extension("lock")).unwrap();
        lock.try_lock().unwrap();
        lock
    };

    let cache = root.0.join("cache");
    let engine = PluginEngine::with_module_cache(cache.clone());
    let lock = hold(&engine);
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| engine.module_within(&wasm, Duration::from_secs(600)));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!waiting.is_finished(), "it waits");
        PluginEngine::compile_to_cache(&wasm, cache.clone()).unwrap();
        waiting.join().unwrap().unwrap();
    });
    assert_eq!(engine.module_cache_hits(), 1);
    assert_eq!(engine.modules_compiled_here(), 0);
    drop(lock);

    let engine = PluginEngine::with_module_cache(root.0.join("cache-stuck"));
    let _lock = hold(&engine);
    engine
        .module_within(&wasm, Duration::from_millis(200))
        .unwrap();
    assert_eq!(engine.modules_compiled_here(), 1);
}

/// A cache folder that cannot be made is done without, compiler and all.
#[test]
fn a_cache_that_cannot_be_written_is_done_without() {
    let root = Root::new("module-cache-unwritable");
    install(&root.0, "hello");
    let wasm = root.0.join("hello").join("hello.wasm");
    let cache = root.0.join("a-file");
    std::fs::write(&cache, b"").unwrap();
    let engine = PluginEngine::with_module_cache(cache.clone())
        .with_compiler(|_, _| panic!("there is no lock to compile under"));
    engine.module(&wasm).unwrap();
    assert_eq!(engine.modules_compiled_here(), 1);
    assert!(PluginEngine::compile_to_cache(&wasm, cache).is_err());
}

// --- The status board's change notices (API 1.8) ---

/// What plugin `id` heard of the status board, in order.
fn heard_status(api: &FakeSession, id: &str) -> Vec<String> {
    api.messages(id)
        .iter()
        .filter(|m| m.contains(" heard status "))
        .cloned()
        .collect()
}

/// A subscriber hears another plugin's changes on the next pass, one per
/// key with its last value however often it was published; nothing for a
/// value set back as it was, nor once it unsubscribed. A plugin cannot
/// subscribe to itself.
#[test]
fn a_subscriber_hears_each_changed_key_once_a_pass() {
    let (_root, mut plugins, mut api) = suite_pair("status-subscribe", engine());
    let (p, a) = (&mut plugins, &mut api);
    assert_eq!(
        order(p, a, "asker", "subscribe OPENAC.SUITE"),
        "asker subscribe OPENAC.SUITE: true"
    );
    assert_eq!(
        order(p, a, "suite", "subscribe openac.suite"),
        "suite subscribe openac.suite: false"
    );
    order(p, a, "suite", "publish-many count 50");
    order(p, a, "suite", "publish mode hunting");
    assert!(
        heard_status(a, "openac.asker").is_empty(),
        "not before the pass"
    );
    p.pump(0.0, None, a);
    assert_eq!(
        heard_status(a, "openac.asker"),
        [
            "asker heard status openac.suite count 50",
            "asker heard status openac.suite mode hunting",
        ]
    );
    order(p, a, "suite", "publish mode resting");
    order(p, a, "suite", "publish mode hunting");
    p.pump(0.0, None, a);
    assert_eq!(
        heard_status(a, "openac.asker").len(),
        2,
        "set back as it was"
    );
    order(p, a, "suite", "publish mode -");
    p.pump(0.0, None, a);
    assert_eq!(
        heard_status(a, "openac.asker").last().unwrap(),
        "asker heard status openac.suite mode -"
    );
    assert_eq!(
        order(p, a, "asker", "unsubscribe openac.suite"),
        "asker unsubscribe openac.suite: true"
    );
    order(p, a, "suite", "publish mode hunting");
    p.pump(0.0, None, a);
    assert_eq!(heard_status(a, "openac.asker").len(), 3);
    assert!(heard_status(a, "openac.suite").is_empty());
}

/// A publisher that stops takes its values with it, and its subscribers
/// hear each withdrawn; the subscription outlasts it, so the publisher
/// started again is heard again.
#[test]
fn a_stopped_publishers_values_are_heard_withdrawn() {
    let (_root, mut plugins, mut api) = suite_pair("status-withdrawn", engine());
    let (p, a) = (&mut plugins, &mut api);
    order(p, a, "asker", "subscribe openac.suite");
    order(p, a, "suite", "publish mode hunting");
    p.pump(0.0, None, a);
    p.request_reload("openac.suite");
    p.pump(0.0, None, a);
    p.pump(0.0, None, a);
    assert_eq!(
        heard_status(a, "openac.asker"),
        [
            "asker heard status openac.suite mode hunting",
            "asker heard status openac.suite mode -",
        ]
    );
    assert_eq!(p.loaded_ids(), ["openac.suite", "openac.asker"]);
    order(p, a, "suite", "publish mode resting");
    p.pump(0.0, None, a);
    assert_eq!(
        heard_status(a, "openac.asker").last().unwrap(),
        "asker heard status openac.suite mode resting"
    );
}

/// Two plugins that answer each other's changes by publishing: a change
/// goes one step a pass, so they cannot loop within one.
#[test]
fn plugins_answering_each_others_changes_go_one_step_a_pass() {
    let (_root, mut plugins, mut api) = suite_pair("status-ping", engine());
    let (p, a) = (&mut plugins, &mut api);
    order(p, a, "asker", "subscribe openac.suite");
    order(p, a, "suite", "subscribe openac.asker");
    order(p, a, "suite", "publish ping 0");
    for _ in 0..3 {
        p.pump(0.0, None, a);
    }
    assert_eq!(
        heard_status(a, "openac.asker"),
        [
            "asker heard status openac.suite ping 0",
            "asker heard status openac.suite ping 2",
        ]
    );
    assert_eq!(
        heard_status(a, "openac.suite"),
        ["suite heard status openac.asker ping 1"]
    );
}
