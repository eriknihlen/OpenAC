//! The WebAssembly engine one process shares, its cache of compiled
//! modules, and the check a module passes before it is instantiated: the
//! API version it was built for, the record layouts it was built with
//! (`ac_plugin_abi::layout`), every import it asks for against the
//! manifest's permissions, and the exports the calling convention needs.
//!
//! The engine is `wasmtime` with its Cranelift compiler: a module is
//! validated and compiled to machine code once per process when it is
//! first loaded, and the machine code is kept in the client's cache folder
//! ([`ModuleCache`]) so the next start loads it instead of compiling.
//! The engine counts no
//! instructions: a call is bounded only by its wall-clock deadline, through
//! epoch interruption, and the engine's watchdog thread moves the epoch on
//! ([`crate::watchdog`]).

use std::collections::HashMap;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use ac_plugin_abi::layout::{PluginLayout, core_shape};
use ac_plugin_abi::{
    API_CURRENT, API_MINIMUM, API_SECTION, ApiVersion, Import, LAYOUT_SECTION, MODULE, exports,
    is_supported,
};
use sha2::{Digest, Sha256};
use wasmtime::wasmparser::{Parser, Payload};
use wasmtime::{Config, Engine, ExternType, FuncType, ImportType, ValType};

use crate::compile_once::{self, Asked, CompilerCommand, Ended, TurnLock};
use crate::manifest::PluginManifest;
use crate::watchdog::{EpochCount, Ticker, TimeLimits};

/// The engine and the modules it has compiled, shared by every session of
/// the process (each session gets its own instance and memory).
#[derive(Debug)]
pub struct PluginEngine {
    engine: Engine,
    modules: Mutex<HashMap<PathBuf, Cached>>,
    /// The compiled modules kept on disk, when the client has a cache
    /// folder.
    disk: Option<ModuleCache>,
    /// Where the engine's modules came from.
    counts: Counts,
    /// How long a call may take.
    limits: TimeLimits,
    /// The thread that moves the epoch on, started with the first plugin
    /// (a process that runs none has no such thread); ended when the
    /// engine is dropped.
    ticker: OnceLock<Result<Ticker, String>>,
    /// The epochs the ticker has counted, which the engine does not show:
    /// a call measures in it the time it lent another plugin, as its
    /// deadline counts it ([`crate::watchdog::EpochCount`]).
    epochs: EpochCount,
}

/// Where an engine's modules came from.
#[derive(Debug, Default)]
struct Counts {
    /// Loaded from the [`ModuleCache`] without compiling or having them
    /// compiled.
    disk_hits: AtomicU64,
    /// Compiled in this process.
    compiled_here: AtomicU64,
}

/// Where a module came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// The cache files, which were there or which another client was just
    /// writing.
    Cache,
    /// Compiled for this client by a process of its own.
    Child,
    /// Compiled in this process.
    Here,
}

#[derive(Debug)]
struct Cached {
    length: u64,
    modified: Option<SystemTime>,
    module: PluginModule,
}

/// A compiled plugin module and the custom sections the client checks
/// (the compiled module keeps none).
#[derive(Debug, Clone)]
pub struct PluginModule {
    module: wasmtime::Module,
    api_section: Option<Vec<u8>>,
    layout_section: Option<Vec<u8>>,
}

impl PluginModule {
    /// Compiles `bytes`, the content of `path` (validating them first), or
    /// loads their machine code from `disk` when it holds this module
    /// compiled by this engine or does so within `wait`, and keeps the
    /// client's custom sections.
    ///
    /// # Errors
    /// The bytes are not a valid module, in words.
    fn new(
        engine: &Engine,
        path: &Path,
        bytes: &[u8],
        disk: Option<&ModuleCache>,
        wait: Duration,
        counts: &Counts,
    ) -> Result<Self, String> {
        let invalid = |error: &dyn std::fmt::Display| {
            format!("entry is not a valid WebAssembly module: {error}")
        };
        let (module, origin) = match disk {
            Some(disk) => disk.load_or_compile(engine, path, bytes, wait),
            None => wasmtime::Module::new(engine, bytes).map(|module| (module, Origin::Here)),
        }
        .map_err(|error| invalid(&error))?;
        match origin {
            Origin::Cache => {
                counts.disk_hits.fetch_add(1, Ordering::Relaxed);
            }
            Origin::Child => {}
            Origin::Here => {
                counts.compiled_here.fetch_add(1, Ordering::Relaxed);
            }
        }
        let mut api_section = None;
        let mut layout_section = None;
        for payload in Parser::new(0).parse_all(bytes) {
            if let Payload::CustomSection(section) = payload.map_err(|error| invalid(&error))? {
                if section.name() == API_SECTION && api_section.is_none() {
                    api_section = Some(section.data().to_vec());
                } else if section.name() == LAYOUT_SECTION && layout_section.is_none() {
                    layout_section = Some(section.data().to_vec());
                }
            }
        }
        Ok(Self {
            module,
            api_section,
            layout_section,
        })
    }

    /// The compiled module.
    pub(crate) fn module(&self) -> &wasmtime::Module {
        &self.module
    }

    /// What the module imports, in its order.
    pub fn imports(&self) -> impl ExactSizeIterator<Item = ImportType<'_>> + '_ {
        self.module.imports()
    }
}

impl Default for PluginEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginEngine {
    /// An engine with epoch interruption (each call's deadline) and no fuel
    /// metering, that compiles each module once, on all cores. A plugin's
    /// import is answered by the session between two steps of the plugin's
    /// call (the call is driven as a future, see `instance.rs`), which
    /// needs wasmtime's async support.
    ///
    /// # Panics
    /// Only when wasmtime cannot run on this computer at all (its compiler
    /// has no backend for the processor).
    #[must_use]
    pub fn new() -> Self {
        let mut config = Config::new();
        config
            .consume_fuel(false)
            .epoch_interruption(true)
            .parallel_compilation(true);
        let engine = Engine::new(&config)
            .unwrap_or_else(|error| panic!("the plugin engine cannot start: {error}"));
        Self {
            engine,
            modules: Mutex::new(HashMap::new()),
            disk: None,
            counts: Counts::default(),
            limits: TimeLimits::default(),
            ticker: OnceLock::new(),
            epochs: EpochCount::default(),
        }
    }

    /// [`Self::new`] with other time limits: shorter deadlines, so a test
    /// of a stuck plugin does not wait ten seconds, or a slow-call warning
    /// out of reach, so a test comparing two sessions does not depend on
    /// how loaded the machine is.
    #[cfg(feature = "test-fixtures")]
    #[must_use]
    pub fn with_time_limits(limits: TimeLimits) -> Self {
        let mut engine = Self::new();
        engine.limits = limits;
        engine
    }

    /// How long a call may take.
    #[must_use]
    pub fn time_limits(&self) -> TimeLimits {
        self.limits
    }

    /// Starts the watchdog thread if it is not running yet.
    ///
    /// # Errors
    /// The thread could not be started: no plugin may run without it (a
    /// stuck one would hold its session forever).
    pub(crate) fn start_watchdog(&self) -> Result<(), String> {
        self.ticker
            .get_or_init(|| Ticker::start(&self.engine, self.epochs.clone()))
            .as_ref()
            .map(|_| ())
            .map_err(Clone::clone)
    }

    /// The epochs the watchdog has counted so far.
    pub(crate) fn epochs(&self) -> EpochCount {
        self.epochs.clone()
    }

    /// [`Self::new`], keeping compiled modules in `directory` (the client's
    /// `<cache>/plugin-modules`, `ac_host::PathSet::plugin_modules_directory`)
    /// so a plugin is compiled once per plugin and client version, not once
    /// per start.
    ///
    /// # Panics
    /// As [`Self::new`].
    #[must_use]
    pub fn with_module_cache(directory: PathBuf) -> Self {
        let mut engine = Self::new();
        engine.disk = Some(ModuleCache::new(&engine.engine, directory));
        engine
    }

    /// This engine, having modules its [`ModuleCache`] lacks compiled by
    /// `compiler`, a process of its own, so that the compiler's memory and
    /// threads end with it. Without a module cache it changes nothing.
    #[must_use]
    pub fn with_compiler(mut self, compiler: CompilerCommand) -> Self {
        if let Some(disk) = &mut self.disk {
            disk.compiler = Some(compiler);
        }
        self
    }

    /// What a [`CompilerCommand`]'s process does: compiles the module in
    /// `wasm` into the module cache in `directory`, unless it is there. It
    /// takes no lock: the client that started it holds the module's.
    ///
    /// # Errors
    /// The file cannot be read or is not a valid module, or the cache
    /// cannot be written.
    pub fn compile_to_cache(wasm: &Path, directory: PathBuf) -> Result<(), String> {
        let bytes = std::fs::read(wasm).map_err(|error| error.to_string())?;
        let engine = Self::new().engine;
        let disk = ModuleCache::new(&engine, directory);
        let (_, key) = disk.key(&bytes);
        let index = disk.index_path_of(&bytes);
        if disk.cached(&engine, &index, &key).is_some() {
            return Ok(());
        }
        disk.compile(&engine, &bytes)
            .map_err(|error| error.to_string())?;
        disk.code_path_of(&bytes)
            .map(|_| ())
            .ok_or_else(|| "the module cache could not be written".to_owned())
    }

    pub(crate) fn engine(&self) -> &Engine {
        &self.engine
    }

    /// The compiled modules kept on disk, if this engine keeps them.
    #[must_use]
    pub fn module_cache(&self) -> Option<&ModuleCache> {
        self.disk.as_ref()
    }

    /// How many modules this engine loaded from its [`ModuleCache`] rather
    /// than compiled or had compiled.
    #[must_use]
    pub fn module_cache_hits(&self) -> u64 {
        self.counts.disk_hits.load(Ordering::Relaxed)
    }

    /// How many modules this engine compiled in this process.
    #[must_use]
    pub fn modules_compiled_here(&self) -> u64 {
        self.counts.compiled_here.load(Ordering::Relaxed)
    }

    /// The module in `path`, compiled once per process; a file whose size
    /// or time changed since is read again (so `/plugin reload` picks up a
    /// rebuilt plugin). It waits as a starting client does
    /// ([`Self::module_within`], [`compile_once::STARTING_WAIT`]).
    ///
    /// # Errors
    /// The file cannot be read or is not a valid module.
    pub fn module(&self, path: &Path) -> Result<PluginModule, String> {
        self.module_within(path, compile_once::STARTING_WAIT)
    }

    /// [`Self::module`], waiting at most `wait` for another process to
    /// compile the module before compiling it in this one.
    ///
    /// # Errors
    /// The file cannot be read or is not a valid module.
    pub fn module_within(&self, path: &Path, wait: Duration) -> Result<PluginModule, String> {
        let metadata =
            std::fs::metadata(path).map_err(|_| format!("entry not found: {}", path.display()))?;
        let length = metadata.len();
        let modified = metadata.modified().ok();
        {
            // A poisoned cache only means another session's load panicked
            // part-way; the map itself is still consistent.
            let modules = self
                .modules
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(cached) = modules.get(path)
                && cached.length == length
                && cached.modified == modified
            {
                return Ok(cached.module.clone());
            }
        }
        let bytes = std::fs::read(path)
            .map_err(|error| format!("entry could not be read: {}: {error}", path.display()))?;
        // Compiled outside the lock: another session's load of another
        // plugin does not wait for this one.
        let module = PluginModule::new(
            &self.engine,
            path,
            &bytes,
            self.disk.as_ref(),
            wait,
            &self.counts,
        )?;
        self.modules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                path.to_path_buf(),
                Cached {
                    length,
                    modified,
                    module: module.clone(),
                },
            );
        Ok(module)
    }
}

/// The first bytes of an index file.
const INDEX_MAGIC: &[u8; 8] = b"OACPMOD2";

/// An index file's length: [`INDEX_MAGIC`], the key, the code's hash.
const INDEX_LENGTH: usize = INDEX_MAGIC.len() + 64 + 32;

/// The extension of an index file.
const INDEX_EXTENSION: &str = "index";

/// The extension of a code file.
const CODE_EXTENSION: &str = "cwasm";

/// The extension of a module's lock file.
const LOCK_EXTENSION: &str = "lock";

/// Compiled plugin modules kept on disk, so a start loads a plugin's
/// machine code instead of compiling it, and every client process running
/// the plugin shares one copy of it in memory. A module has two files:
///
/// - the code file, `<SHA-256 of the machine code>.cwasm`, exactly what
///   `Module::serialize` returned (wasmtime maps it as it is);
/// - the index file, named by the SHA-256 of the `.wasm` and of everything
///   the machine code depends on (wasmtime's version, the engine's
///   settings, the processor's features:
///   `Engine::precompile_compatibility_hash`), which holds
///   [`INDEX_MAGIC`], those two hashes and the code file's. A plugin
///   update, a client update or another processor therefore misses and
///   compiles again.
///
/// A code file is mapped by the processes that run it, so it is never
/// written in place: a file is written whole under a name of its own and
/// renamed. As its name is its content, whatever is renamed over it holds
/// the same bytes, and where a mapped file cannot be replaced (Windows)
/// there is no need to. The code file is written before the index: a
/// crash in between leaves a code file the next compile finds again. An
/// index or code file that does not match its hashes (a torn write, a disk
/// error, an edit) is ignored and written again.
///
/// The clients that start together after an update all miss. One of them
/// compiles, or has a process of its own do it, and the others wait for its
/// files ([`crate::compile_once`]); an empty lock file, named as the index,
/// says whose turn it is.
#[derive(Debug, Clone)]
pub struct ModuleCache {
    directory: PathBuf,
    /// The SHA-256 of the engine's compatibility hash.
    engine_key: [u8; 32],
    /// What compiles a module in a process of its own, if anything does.
    compiler: Option<CompilerCommand>,
    /// Waiting for another process went on for too long once: this client
    /// does not do it again, so one that hangs costs it one wait, not one
    /// for every plugin.
    waited_in_vain: Arc<AtomicBool>,
}

/// Whether a client that missed the cache is the one to compile.
enum Turn {
    /// It is, and holds the lock while it does.
    Ours(TurnLock),
    /// Another client finished the module meanwhile.
    Ready(wasmtime::Module),
    /// There is no telling: no lock to be had, or no more time to wait.
    Unknown,
}

/// Feeds a `Hash` into SHA-256 (the standard hasher's output is neither
/// wide nor stable enough to name a file by).
struct Sha256Hasher(Sha256);

impl Hasher for Sha256Hasher {
    fn finish(&self) -> u64 {
        // Only `write` is used; the digest is read with `finalize`.
        0
    }

    fn write(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

impl ModuleCache {
    /// The cache in `directory` for modules compiled by `engine`.
    #[must_use]
    fn new(engine: &Engine, directory: PathBuf) -> Self {
        let mut hasher = Sha256Hasher(Sha256::new());
        engine.precompile_compatibility_hash().hash(&mut hasher);
        Self {
            directory,
            engine_key: hasher.0.finalize().into(),
            compiler: None,
            waited_in_vain: Arc::default(),
        }
    }

    /// The folder.
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// The index file of `bytes` compiled by this engine.
    #[must_use]
    pub fn index_path_of(&self, bytes: &[u8]) -> PathBuf {
        let (module_key, _) = self.key(bytes);
        self.directory
            .join(format!("{}.{INDEX_EXTENSION}", self.name(&module_key)))
    }

    /// The code file `bytes` compiled by this engine is kept in, when its
    /// index file names one.
    #[must_use]
    pub fn code_path_of(&self, bytes: &[u8]) -> Option<PathBuf> {
        let (_, key) = self.key(bytes);
        let hash = Self::read_index(&self.index_path_of(bytes), &key)?;
        Some(self.code_path(&hash))
    }

    /// The code file whose content has this SHA-256.
    fn code_path(&self, hash: &[u8; 32]) -> PathBuf {
        self.directory
            .join(format!("{}.{CODE_EXTENSION}", hex(hash)))
    }

    /// What a module's index file is called.
    fn name(&self, module_key: &[u8; 32]) -> String {
        format!("{}-{}", hex(module_key), hex(&self.engine_key[..8]))
    }

    fn key(&self, bytes: &[u8]) -> ([u8; 32], [u8; 64]) {
        let module_key: [u8; 32] = Sha256::digest(bytes).into();
        let mut key = [0u8; 64];
        key[..32].copy_from_slice(&module_key);
        key[32..].copy_from_slice(&self.engine_key);
        (module_key, key)
    }

    /// The module `bytes` (the content of `path`) compiles to, and where it
    /// came from: its cache files when they hold it, or do within `wait`
    /// because another client is compiling it, else compiled and written
    /// there (a write that fails only means the next start compiles again).
    ///
    /// # Errors
    /// The bytes are not a valid module.
    fn load_or_compile(
        &self,
        engine: &Engine,
        path: &Path,
        bytes: &[u8],
        wait: Duration,
    ) -> wasmtime::Result<(wasmtime::Module, Origin)> {
        let (_, key) = self.key(bytes);
        let index = self.index_path_of(bytes);
        if let Some(module) = self.cached(engine, &index, &key) {
            return Ok((module, Origin::Cache));
        }
        let deadline = Instant::now() + wait;
        // The lock is held to the end of the function.
        let _lock = match self.wait_for_turn(engine, &index, &key, deadline) {
            Turn::Ready(module) => return Ok((module, Origin::Cache)),
            Turn::Unknown => None,
            Turn::Ours(lock) => {
                if let Some(module) = self.compile_in_child(engine, path, &index, &key, deadline) {
                    return Ok((module, Origin::Child));
                }
                Some(lock)
            }
        };
        self.compile(engine, bytes)
            .map(|module| (module, Origin::Here))
    }

    /// The module in the cache files, when they hold it.
    fn cached(&self, engine: &Engine, index: &Path, key: &[u8; 64]) -> Option<wasmtime::Module> {
        let hash = Self::read_index(index, key)?;
        Self::load(engine, &self.code_path(&hash), &hash)
    }

    /// Waits for the lock of the module whose index file is `index`, or for
    /// its files, whichever comes first, at most until `deadline`.
    fn wait_for_turn(
        &self,
        engine: &Engine,
        index: &Path,
        key: &[u8; 64],
        deadline: Instant,
    ) -> Turn {
        if std::fs::create_dir_all(&self.directory).is_err() {
            return Turn::Unknown;
        }
        let lock_path = index.with_extension(LOCK_EXTENSION);
        // An index is there although the module was not found: its code file
        // is damaged or gone. Only the lock says when that is mended.
        let damaged = Self::read_index(index, key).is_some();
        loop {
            match compile_once::ask(&lock_path) {
                // Another client may have compiled it just before.
                Asked::Locked(lock) => {
                    return self
                        .cached(engine, index, key)
                        .map_or(Turn::Ours(lock), Turn::Ready);
                }
                Asked::Unavailable => return Turn::Unknown,
                Asked::Busy => {}
            }
            // The index is written last. Seen from here, the many clients
            // waiting load the module side by side, not one lock after
            // another.
            if !damaged && let Some(module) = self.cached(engine, index, key) {
                return Turn::Ready(module);
            }
            if self.waited_in_vain.load(Ordering::Relaxed) || Instant::now() >= deadline {
                self.waited_in_vain.store(true, Ordering::Relaxed);
                return Turn::Unknown;
            }
            std::thread::sleep(compile_once::LOOK_AGAIN);
        }
    }

    /// Has the module in `path` compiled into the cache by a process of its
    /// own, at most until `deadline`, and loads it from there. `None` when
    /// there is no such process or it did not do it.
    fn compile_in_child(
        &self,
        engine: &Engine,
        path: &Path,
        index: &Path,
        key: &[u8; 64],
        deadline: Instant,
    ) -> Option<wasmtime::Module> {
        let compiler = self.compiler?;
        if self.waited_in_vain.load(Ordering::Relaxed) {
            return None;
        }
        match compile_once::run(compiler, path, &self.directory, deadline) {
            // Nothing is taken on trust: the files are checked as ever.
            Ended::Done => self.cached(engine, index, key),
            Ended::Failed => None,
            Ended::TooLong => {
                self.waited_in_vain.store(true, Ordering::Relaxed);
                None
            }
        }
    }

    /// Compiles `bytes` in this process and writes the cache files.
    ///
    /// # Errors
    /// The bytes are not a valid module.
    fn compile(&self, engine: &Engine, bytes: &[u8]) -> wasmtime::Result<wasmtime::Module> {
        let (module_key, key) = self.key(bytes);
        let index = self.index_path_of(bytes);
        let compiled = wasmtime::Module::new(engine, bytes)?;
        let kept = compiled.serialize().ok().and_then(|code| {
            let hash: [u8; 32] = Sha256::digest(&code).into();
            let path = self.code_path(&hash);
            self.store(&index, &key, &path, &hash, &code)
                .then_some((path, hash))
        });
        let Some((path, hash)) = kept else {
            return Ok(compiled);
        };
        // Where clients before the index files kept this module: header and
        // code in one file, which nothing maps.
        let _ = std::fs::remove_file(
            self.directory
                .join(format!("{}.{CODE_EXTENSION}", self.name(&module_key))),
        );
        // The file is shared with the other clients; what was just compiled
        // is this process's alone.
        Ok(Self::load(engine, &path, &hash).unwrap_or(compiled))
    }

    /// The code hash in an index file, when its header and key match.
    fn read_index(path: &Path, key: &[u8; 64]) -> Option<[u8; 32]> {
        let index = std::fs::read(path).ok()?;
        if index.len() != INDEX_LENGTH {
            return None;
        }
        let (magic, rest) = index.split_at(INDEX_MAGIC.len());
        let (stored_key, hash) = rest.split_at(key.len());
        if magic != INDEX_MAGIC || stored_key != key {
            return None;
        }
        hash.try_into().ok()
    }

    /// The module in the code file at `path`, when the file's content has
    /// the SHA-256 `hash`: mapped, so that processes share its pages, or
    /// copied where it cannot be (a cache folder on a volume that allows no
    /// executable mappings).
    fn load(engine: &Engine, path: &Path, hash: &[u8; 32]) -> Option<wasmtime::Module> {
        let file = open_code_file(path).ok()?;
        if sha256_of(&file).ok()? != *hash {
            return None;
        }
        // SAFETY: wasmtime runs the file as machine code without checking
        // it, so it must be what `Module::serialize` wrote for this engine,
        // and must stay so while the module lives. It is: the file sits in
        // the client's own cache folder, which only this client writes; the
        // index that names it carries the hash of the `.wasm` it was
        // compiled from and of this engine's compatibility hash (wasmtime's
        // version and settings, the processor's features); and the SHA-256
        // of its content was checked above through this same open file, so
        // a torn, damaged or swapped file never reaches here. It stays so
        // because no client ever writes to a code file: `write_file` writes
        // a file of its own and renames it, which leaves a file already
        // open or mapped as it was, and on Windows this open file also
        // refuses every writer. wasmtime checks its own header and the
        // engine's compatibility once more and refuses a mismatch with an
        // error. Someone able to write this folder can also replace the
        // client's own executable beside it, so the cache adds no new way
        // in.
        #[allow(unsafe_code)]
        let mapped = unsafe { wasmtime::Module::deserialize_open_file(engine, file) };
        if let Ok(module) = mapped {
            return Some(module);
        }
        let code = std::fs::read(path).ok()?;
        if Sha256::digest(&code).as_slice() != hash {
            return None;
        }
        // SAFETY: as above, for this copy of the file: its hash was checked,
        // and nothing but this function has it.
        #[allow(unsafe_code)]
        let copied = unsafe { wasmtime::Module::deserialize(engine, &code) };
        copied.ok()
    }

    /// Writes a module's code file, then its index file. False when either
    /// is not there afterwards.
    fn store(
        &self,
        index: &Path,
        key: &[u8; 64],
        code_path: &Path,
        hash: &[u8; 32],
        code: &[u8],
    ) -> bool {
        // Kept already when another client compiled it at the same time or
        // when only the index was missing: that file may be mapped, so it is
        // left alone.
        let kept = || {
            open_code_file(code_path)
                .and_then(|file| sha256_of(&file))
                .is_ok_and(|found| found == *hash)
        };
        if std::fs::create_dir_all(&self.directory).is_err() {
            return false;
        }
        // Asked again after a failed write: another client's may have come
        // first.
        if !kept() && write_file(code_path, code).is_err() && !kept() {
            return false;
        }
        let mut content = Vec::with_capacity(INDEX_LENGTH);
        content.extend_from_slice(INDEX_MAGIC);
        content.extend_from_slice(key);
        content.extend_from_slice(hash);
        write_file(index, &content).is_ok()
    }
}

/// Opens a code file to be read and mapped. On Windows the mapping needs
/// the right to execute, and no one may write to the file or replace it
/// while it is open.
fn open_code_file(path: &Path) -> std::io::Result<File> {
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        /// `FILE_GENERIC_READ | FILE_GENERIC_EXECUTE`.
        const READ_AND_EXECUTE: u32 = 0x0012_0089 | 0x0012_00A0;
        /// `FILE_SHARE_READ`.
        const SHARE_READ: u32 = 1;
        options.access_mode(READ_AND_EXECUTE).share_mode(SHARE_READ);
    }
    options.open(path)
}

/// The SHA-256 of a file's content, read a piece at a time (a plugin's
/// machine code is tens of megabytes).
fn sha256_of(mut file: &File) -> std::io::Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    let mut piece = vec![0u8; 64 * 1024];
    loop {
        match file.read(&mut piece) {
            Ok(0) => return Ok(hasher.finalize().into()),
            Ok(read) => hasher.update(&piece[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Puts a file at `path` through a temporary file renamed into place, so a
/// reader never sees half of one and one already open keeps its content.
/// The temporary file is this call's alone: two sessions of one process may
/// be loading the same plugin, and writing on into a file the other just
/// renamed would change it under its readers.
fn write_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    static WRITES: AtomicU64 = AtomicU64::new(0);
    let temporary = path.with_extension(format!(
        "{}-{}.tmp",
        std::process::id(),
        WRITES.fetch_add(1, Ordering::Relaxed)
    ));
    // One a crashed process with this id left behind.
    let _ = std::fs::remove_file(&temporary);
    let written = File::create_new(&temporary)
        .and_then(|mut file| file.write_all(content))
        .and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// What the client checked a module for, and the imports to link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedModule {
    /// The API version in the module's `openac.api` section.
    pub api_version: ApiVersion,
    /// The client functions it imports, all allowed.
    pub imports: Vec<Import>,
}

/// Whether the manifest's API version is one this client loads.
///
/// # Errors
/// OpenAC's wording, with both versions.
pub fn check_api_version(manifest: &PluginManifest) -> Result<(), String> {
    if is_supported(manifest.api_version) {
        Ok(())
    } else {
        Err(format!(
            "plugin '{}' declares apiVersion {}, but this build supports {API_MINIMUM}..{API_CURRENT}",
            manifest.id, manifest.api_version
        ))
    }
}

/// The words every refusal of [`check_layout`] carries.
pub const LAYOUT_REFUSAL: &str = "built against a different plugin API layout";

/// Whether the module, built for API `api_version`, was built against this
/// client's record layouts (`ac_plugin_abi::layout`): its `openac.layout`
/// section must hold this client's core shape at that version (the start
/// record, the events that version had, the callbacks:
/// `ac_plugin_abi::layout::core_shape`) and, for every client function it
/// imports, this client's shape of that function at that version
/// (`Import::shape_at`). A function it does not import is not compared, so
/// a plugin built before an import was added still loads; nor is an event
/// a later version added, which the session never sends it, or a record
/// field a later version added, which the session leaves out of what it
/// sends it. A module without the section was built by an SDK from
/// before the fingerprint and is refused the same way (its records may
/// differ from this client's). Imports this client does not have are left
/// to [`check_module`].
///
/// # Errors
/// The section is missing or malformed, or a shape differs; the message
/// carries [`LAYOUT_REFUSAL`] and tells the author to rebuild.
pub fn check_layout(module: &PluginModule, api_version: ApiVersion) -> Result<(), String> {
    let refuse = |why: String| {
        Err(format!(
            "the .wasm was {LAYOUT_REFUSAL} ({why}); rebuild it against this client's SDK"
        ))
    };
    let Some(section) = &module.layout_section else {
        return refuse(format!(
            "it has no {LAYOUT_SECTION} section: an SDK from before layout fingerprints"
        ));
    };
    let Some(built) = PluginLayout::parse(section) else {
        return refuse(format!("its {LAYOUT_SECTION} section is malformed"));
    };
    if built.core != core_shape(api_version) {
        return refuse("its start record, events or callbacks differ from this client's".into());
    }
    for import in module.imports() {
        if import.module() != MODULE {
            continue;
        }
        let name = import.name();
        if let Some(known) = Import::from_name(name)
            && built.import_shape(name) != Some(known.shape_at(api_version))
        {
            return refuse(format!(
                "the request or reply of {MODULE}.{name} differs from this client's"
            ));
        }
    }
    Ok(())
}

/// The value types of the calling convention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    I32,
    I64,
}

/// Whether `ty` takes exactly `params` and returns exactly `results`.
fn signature_is(ty: &FuncType, params: &[Kind], results: &[Kind]) -> bool {
    let same = |types: &mut dyn ExactSizeIterator<Item = ValType>, kinds: &[Kind]| {
        types.len() == kinds.len()
            && types.zip(kinds).all(|(ty, kind)| match kind {
                Kind::I32 => matches!(ty, ValType::I32),
                Kind::I64 => matches!(ty, ValType::I64),
            })
    };
    same(&mut ty.params(), params) && same(&mut ty.results(), results)
}

/// Checks a module against its manifest before anything of it runs.
///
/// # Errors
/// The first problem, in words that name the import or export at fault.
pub fn check_module(
    module: &PluginModule,
    manifest: &PluginManifest,
) -> Result<CheckedModule, String> {
    let section = module.api_section.as_deref().ok_or_else(|| {
        format!(
            "the .wasm has no {API_SECTION} section (it was not built with the openac-plugin SDK)"
        )
    })?;
    let api_version = std::str::from_utf8(section)
        .ok()
        .and_then(ApiVersion::parse)
        .ok_or_else(|| format!("the .wasm's {API_SECTION} section is malformed"))?;
    if api_version != manifest.api_version {
        return Err(format!(
            "the .wasm was built for API {api_version} but plugin.json says {}",
            manifest.api_version
        ));
    }
    check_layout(module, api_version)?;

    let mut imports = Vec::new();
    for import in module.imports() {
        let (module_name, name) = (import.module(), import.name());
        if module_name != MODULE {
            return Err(format!(
                "imports {module_name}.{name}, which this client does not provide (plugins get \
                 only the {MODULE} functions; no WASI)"
            ));
        }
        let Some(known) = Import::from_name(name) else {
            return Err(format!(
                "imports {MODULE}.{name}, which API {API_CURRENT} of this client does not have \
                 (the plugin was built for API {api_version})"
            ));
        };
        if !known.since().is_at_most(api_version) {
            return Err(format!(
                "imports {MODULE}.{name}, which API {} added (the plugin was built for API \
                 {api_version})",
                known.since()
            ));
        }
        let ExternType::Func(ty) = import.ty() else {
            return Err(format!(
                "imports {MODULE}.{name} as something other than a function"
            ));
        };
        if !signature_is(&ty, &[Kind::I32, Kind::I32], &[Kind::I32]) {
            return Err(format!("imports {MODULE}.{name} with the wrong signature"));
        }
        if let Some(permission) = known.permission()
            && !manifest.allows(permission)
        {
            return Err(format!(
                "imports {MODULE}.{name}, which needs the '{}' permission plugin.json does not \
                 declare",
                permission.name()
            ));
        }
        if !imports.contains(&known) {
            imports.push(known);
        }
    }

    let expected: [(&str, &[Kind], &[Kind]); 5] = [
        (exports::ALLOC, &[Kind::I32], &[Kind::I32]),
        (exports::ENABLE, &[Kind::I32, Kind::I32], &[Kind::I64]),
        (exports::DISABLE, &[], &[]),
        (exports::TICK, &[], &[]),
        (exports::EVENT, &[Kind::I32, Kind::I32], &[]),
    ];
    let has_memory = module
        .module
        .exports()
        .any(|e| e.name() == exports::MEMORY && matches!(e.ty(), ExternType::Memory(_)));
    if !has_memory {
        return Err(format!("the .wasm does not export its {}", exports::MEMORY));
    }
    for (name, params, results) in expected {
        let export = module
            .module
            .exports()
            .find(|e| e.name() == name)
            .ok_or_else(|| format!("the .wasm does not export {name}"))?;
        match export.ty() {
            ExternType::Func(ty) if signature_is(&ty, params, results) => {}
            _ => return Err(format!("the .wasm exports {name} with the wrong signature")),
        }
    }
    Ok(CheckedModule {
        api_version,
        imports,
    })
}
