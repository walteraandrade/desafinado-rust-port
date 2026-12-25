use desafinado_core::log_err::{LogErr, MissingIsRemoved};
use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use desafinado_ai::records::AiCallRecord;

use desafinado_ai::default_model::resolve_model;
use desafinado_platform::{
    files::write_atomic_unconditionally,
    key::{FsKeyFile, KeyStore, SecretServiceKeyring, key_file_path},
    records::AiCallLog,
    user_data::user_data_dir,
};

pub struct Services {
    pub user_data: PathBuf,
    pub keys: KeyStore,
    pub log: AiCallLog,
    pub model: Mutex<String>,
    pending: Mutex<BTreeMap<u64, AiCallRecord>>,
    next_pending: AtomicU64,
    unrecorded: AtomicU64,
}

/// Reads the key on its own thread: the system keyring answers over D-Bus and may be slow,
/// or wait for the user to unlock it, and the window must not wait with it.
fn load_key(services: &Arc<Services>) {
    let loading = Arc::clone(services);
    let thread = std::thread::Builder::new()
        .name("load-key".into())
        .spawn(move || {
            loading.keys.load();
        });
    if thread.log_err().is_none() {
        services.keys.load();
    }
}

const MODEL_FILE: &str = "model.txt";

impl Services {
    pub fn hold_record(&self, record: AiCallRecord) -> u64 {
        let id = self.next_pending.fetch_add(1, Ordering::Relaxed);
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, record);
        id
    }

    pub fn complete_record(&self, id: u64, record: AiCallRecord) {
        let held = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        if held.is_some() {
            self.append_record(&record);
        }
    }

    pub fn flush_records(&self) {
        let held =
            std::mem::take(&mut *self.pending.lock().unwrap_or_else(PoisonError::into_inner));
        for record in held.values() {
            self.append_record(record);
        }
    }

    pub fn append_record(&self, record: &AiCallRecord) {
        if self.log.append(record).log_err().is_none() {
            self.unrecorded.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// AI calls made since launch whose record could not be written, so their cost is missing.
    pub fn unrecorded_calls(&self) -> u64 {
        self.unrecorded.load(Ordering::Relaxed)
    }

    pub fn load() -> Arc<Self> {
        let user_data = user_data_dir();
        std::fs::create_dir_all(&user_data).log_err();
        let keys = KeyStore::new(
            Box::new(SecretServiceKeyring),
            Box::new(FsKeyFile::new(key_file_path(&user_data))),
        );
        keys.expect_load();
        let configured = std::fs::read_to_string(user_data.join(MODEL_FILE))
            .ok()
            .filter(|text| !text.trim().is_empty())
            .or_else(|| std::env::var("DESAFINADO_MODEL").ok());
        let services = Arc::new(Self {
            log: AiCallLog::new(&user_data),
            model: Mutex::new(resolve_model(configured.as_deref())),
            pending: Mutex::new(BTreeMap::new()),
            next_pending: AtomicU64::new(0),
            unrecorded: AtomicU64::new(0),
            keys,
            user_data,
        });
        load_key(&services);
        services
    }

    pub fn model(&self) -> String {
        self.model
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_model(&self, model: &str) -> io::Result<()> {
        let model = resolve_model(Some(model));
        write_atomic_unconditionally(&self.user_data.join(MODEL_FILE), &model)?;
        *self.model.lock().unwrap_or_else(PoisonError::into_inner) = model;
        Ok(())
    }

    pub fn default_model(&self) -> String {
        resolve_model(std::env::var("DESAFINADO_MODEL").ok().as_deref())
    }

    pub fn model_choice(&self) -> Option<String> {
        std::fs::read_to_string(self.user_data.join(MODEL_FILE))
            .ok()
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
    }

    pub fn use_default_model(&self) -> io::Result<()> {
        std::fs::remove_file(self.user_data.join(MODEL_FILE)).missing_is_removed()?;
        *self.model.lock().unwrap_or_else(PoisonError::into_inner) = self.default_model();
        Ok(())
    }
}
