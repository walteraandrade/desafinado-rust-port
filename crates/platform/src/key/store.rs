use desafinado_core::log_err::LogErr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use desafinado_ai::api_key::ApiKey;
use serde::{Deserialize, Serialize};

use super::base64;

pub const KEY_FILE_NAME: &str = "openrouter-key.json";

pub fn key_file_path(user_data_dir: &Path) -> PathBuf {
    user_data_dir.join(KEY_FILE_NAME)
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("keyring failure: {0}")]
pub struct KeyringError(pub String);

/// The keyring has not given the stored key yet, for example because it is locked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The system keyring has not given the OpenRouter key yet. Unlock it and try again.")]
pub struct KeyNotRead;

pub trait Keyring: Send + Sync {
    fn available(&self) -> bool;
    fn backend(&self) -> String;
    fn set(&self, secret: &str) -> Result<(), KeyringError>;
    fn get(&self) -> Result<Option<String>, KeyringError>;
    fn delete(&self) -> Result<(), KeyringError>;
}

pub trait KeyFile: Send + Sync {
    fn read(&self) -> io::Result<Option<String>>;
    fn write(&self, content: &str) -> io::Result<()>;
    fn remove(&self) -> io::Result<()>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KeyStorage {
    Keyring,
    PlainText,
    Session,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyDetails {
    pub present: bool,
    pub storage: KeyStorage,
    pub keyring_available: bool,
    pub keyring_stored: bool,
    pub backend: String,
    pub unreadable: bool,
    /// The stored key is still being read, so the rest is not known yet.
    pub reading: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum StoredFormat {
    Keyring,
    PlainText,
}

impl StoredFormat {
    fn as_storage(self) -> KeyStorage {
        match self {
            Self::Keyring => KeyStorage::Keyring,
            Self::PlainText => KeyStorage::PlainText,
        }
    }
}

#[derive(Serialize)]
struct StoredOut<'a> {
    version: u8,
    storage: StoredFormat,
    data: &'a str,
}

#[derive(Debug, Clone)]
struct Held {
    key: Option<ApiKey>,
    storage: KeyStorage,
    unreadable: bool,
}

impl Held {
    fn none() -> Self {
        Self {
            key: None,
            storage: KeyStorage::None,
            unreadable: false,
        }
    }

    fn unreadable() -> Self {
        Self {
            unreadable: true,
            ..Self::none()
        }
    }

    fn with(key: &str, storage: KeyStorage) -> Self {
        Self {
            key: ApiKey::new(key),
            storage,
            unreadable: false,
        }
    }
}

#[derive(Clone)]
struct State {
    /// The stored key is still being read, which can take as long as the keyring needs
    /// (it may be asking the user to unlock it).
    loading: bool,
    /// The key is being saved or removed, which can take as long.
    changing: bool,
    held: Held,
    on_disk: Option<StoredFormat>,
    keyring_available: bool,
}

pub struct KeyStore {
    keyring: Box<dyn Keyring>,
    file: Box<dyn KeyFile>,
    /// Never held while the keyring answers.
    state: Mutex<State>,
    settled: Condvar,
    /// Held through a change, so that changes run one after the other.
    changes: Mutex<()>,
    /// What [`Self::status`] shows.
    shown: Mutex<KeyDetails>,
}

/// Ends the load however it ends, so nothing waits for a key that will not come.
struct EndLoad<'a>(&'a KeyStore);

impl Drop for EndLoad<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.loading = false;
        self.0.show(&state);
        self.0.settled.notify_all();
    }
}

fn details(state: &State, backend: String) -> KeyDetails {
    KeyDetails {
        present: state.held.key.is_some(),
        storage: state.held.storage,
        keyring_available: state.keyring_available,
        keyring_stored: state.on_disk == Some(StoredFormat::Keyring),
        backend,
        unreadable: state.held.unreadable,
        reading: state.loading,
    }
}

/// Ends a change however it ends, for the same reason.
struct EndChange<'a>(&'a KeyStore);

impl Drop for EndChange<'_> {
    fn drop(&mut self) {
        self.0.lock().changing = false;
        self.0.settled.notify_all();
    }
}

const KEYRING_DATA: &str = "openrouter-key";

fn parse_stored(text: &str) -> Option<(StoredFormat, String)> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let object = value.as_object()?;
    if object.get("version")?.as_u64()? != 1 {
        return None;
    }
    let format = match object.get("storage")?.as_str()? {
        "keyring" => StoredFormat::Keyring,
        "plain-text" => StoredFormat::PlainText,
        _ => return None,
    };
    Some((format, object.get("data")?.as_str()?.to_owned()))
}

fn serialize(format: StoredFormat, data: &str) -> String {
    serde_json::to_string(&StoredOut {
        version: 1,
        storage: format,
        data,
    })
    .unwrap_or_default()
}

impl KeyStore {
    pub fn new(keyring: Box<dyn Keyring>, file: Box<dyn KeyFile>) -> Self {
        let state = State {
            loading: false,
            changing: false,
            held: Held::none(),
            on_disk: None,
            keyring_available: false,
        };
        Self {
            shown: Mutex::new(details(&state, keyring.backend())),
            keyring,
            file,
            state: Mutex::new(state),
            settled: Condvar::new(),
            changes: Mutex::new(()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_loaded(&self) -> std::sync::MutexGuard<'_, State> {
        self.settled
            .wait_while(self.lock(), |state| state.loading || state.changing)
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn show(&self, state: &State) -> KeyDetails {
        let details = details(state, self.keyring.backend());
        self.shown
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone_from(&details);
        details
    }

    /// What is known now. Never waits for the keyring, so the UI thread may ask.
    pub fn status(&self) -> KeyDetails {
        self.shown
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Waits for the stored key to be read, so not for the UI thread.
    pub fn loaded_status(&self) -> KeyDetails {
        details(&self.lock_loaded(), self.keyring.backend())
    }

    /// The key. Waits up to `patience` for the stored one to be read, so not for the UI thread.
    pub fn current(&self, patience: Duration) -> Result<Option<ApiKey>, KeyNotRead> {
        let (state, _) = self
            .settled
            .wait_timeout_while(self.lock(), patience, |state| {
                state.loading || state.changing
            })
            .unwrap_or_else(PoisonError::into_inner);
        if state.loading || state.changing {
            return Err(KeyNotRead);
        }
        Ok(state.held.key.clone())
    }

    /// Says that [`Self::load`] is about to run on another thread, so that whoever needs the
    /// key from here on waits for it.
    pub fn expect_load(&self) {
        let mut state = self.lock();
        state.loading = true;
        self.show(&state);
    }

    /// Reads the stored key without holding up [`Self::status`]. A key saved or removed in
    /// the meantime wins over what was read.
    pub fn load(&self) -> KeyDetails {
        self.expect_load();
        let _end = EndLoad(self);
        let keyring_available = self.keyring.available();
        let text = self.file.read();
        let stored = match &text {
            Ok(Some(text)) => parse_stored(text),
            _ => None,
        };
        let on_disk = stored.as_ref().map(|(format, _)| *format);
        let held = match (&text, stored) {
            (Ok(None), _) => Held::none(),
            (Err(_), _) | (Ok(Some(_)), None) => Held::unreadable(),
            (Ok(Some(_)), Some((format, data))) => self.decrypt(keyring_available, format, &data),
        };
        let mut state = self.lock();
        if state.loading {
            state.keyring_available = keyring_available;
            state.on_disk = on_disk;
            state.loading = false;
            state.held = held;
        }
        self.show(&state)
    }

    fn decrypt(&self, keyring_available: bool, format: StoredFormat, data: &str) -> Held {
        let key = match format {
            StoredFormat::PlainText => {
                base64::decode(data).and_then(|bytes| String::from_utf8(bytes).ok())
            }
            StoredFormat::Keyring => {
                if !keyring_available {
                    return Held::unreadable();
                }
                self.keyring.get().log_warn().flatten()
            }
        };
        match key {
            Some(key) if !key.is_empty() => Held::with(&key, format.as_storage()),
            _ => Held::unreadable(),
        }
    }

    /// Runs `change` on a copy of the state, without the lock, and keeps what it leaves. Ends a
    /// load still running: what was changed wins over what it reads.
    fn change(&self, change: impl FnOnce(&mut State)) -> KeyDetails {
        let _turn = self.changes.lock().unwrap_or_else(PoisonError::into_inner);
        let _end = EndChange(self);
        let mut next = {
            let mut state = self.lock();
            state.loading = false;
            state.changing = true;
            state.clone()
        };
        change(&mut next);
        let mut state = self.lock();
        *state = next;
        self.show(&state)
    }

    fn persist(&self, state: &mut State, key: &str, format: StoredFormat) -> Option<Held> {
        let data = match format {
            StoredFormat::Keyring => {
                self.keyring.set(key).log_warn()?;
                KEYRING_DATA.to_owned()
            }
            StoredFormat::PlainText => base64::encode(key.as_bytes()),
        };
        if self.file.write(&serialize(format, &data)).is_err() {
            if format == StoredFormat::Keyring
                && self.stored_format() != Some(StoredFormat::Keyring)
            {
                self.keyring.delete().log_err();
            }
            return None;
        }
        state.on_disk = Some(format);
        Some(Held::with(key, format.as_storage()))
    }

    fn stored_format(&self) -> Option<StoredFormat> {
        let text = self.file.read().log_warn().flatten()?;
        parse_stored(&text).map(|(format, _)| format)
    }

    fn keep_for_session(&self, state: &mut State, key: &str) -> Held {
        state.on_disk = self.stored_format();
        if state.on_disk != Some(StoredFormat::Keyring) {
            self.file.remove().log_err();
            state.on_disk = None;
        }
        Held::with(key, KeyStorage::Session)
    }

    pub fn save(&self, key: &str) -> KeyDetails {
        self.change(|state| {
            state.keyring_available = self.keyring.available();
            let persisted = if state.keyring_available {
                self.persist(state, key, StoredFormat::Keyring)
            } else {
                None
            };
            state.held = match persisted {
                Some(held) => held,
                None => self.keep_for_session(state, key),
            };
        })
    }

    pub fn keep_as_plain_text(&self) -> KeyDetails {
        self.change(|state| {
            if let (Some(key), KeyStorage::Session) = (state.held.key.clone(), state.held.storage)
                && let Some(held) = self.persist(state, key.expose(), StoredFormat::PlainText)
            {
                state.held = held;
            }
        })
    }

    pub fn clear(&self) -> KeyDetails {
        self.change(|state| {
            self.file.remove().log_err();
            self.keyring.delete().log_err();
            state.on_disk = None;
            state.held = Held::none();
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const NOW: Duration = Duration::ZERO;

    #[derive(Default)]
    struct FakeKeyringState {
        available: bool,
        secret: Option<String>,
        fail_set: bool,
        sets: u32,
    }

    #[derive(Clone)]
    struct FakeKeyring(Arc<Mutex<FakeKeyringState>>);

    impl FakeKeyring {
        fn new(available: bool) -> Self {
            Self(Arc::new(Mutex::new(FakeKeyringState {
                available,
                ..Default::default()
            })))
        }
        fn with<T>(&self, f: impl FnOnce(&mut FakeKeyringState) -> T) -> T {
            f(&mut self.0.lock().unwrap())
        }
    }

    impl Keyring for FakeKeyring {
        fn available(&self) -> bool {
            self.with(|s| s.available)
        }
        fn backend(&self) -> String {
            "fake".into()
        }
        fn set(&self, secret: &str) -> Result<(), KeyringError> {
            self.with(|s| {
                if s.fail_set || !s.available {
                    return Err(KeyringError("no".into()));
                }
                s.secret = Some(secret.to_owned());
                s.sets += 1;
                Ok(())
            })
        }
        fn get(&self) -> Result<Option<String>, KeyringError> {
            self.with(|s| {
                if s.available {
                    Ok(s.secret.clone())
                } else {
                    Err(KeyringError("locked".into()))
                }
            })
        }
        fn delete(&self) -> Result<(), KeyringError> {
            self.with(|s| {
                s.secret = None;
                Ok(())
            })
        }
    }

    #[derive(Default)]
    struct FileState {
        content: Option<String>,
        fail_read: bool,
        fail_write: bool,
    }

    #[derive(Clone, Default)]
    struct FakeFile(Arc<Mutex<FileState>>);

    impl FakeFile {
        fn with<T>(&self, f: impl FnOnce(&mut FileState) -> T) -> T {
            f(&mut self.0.lock().unwrap())
        }
        fn content(&self) -> Option<String> {
            self.with(|s| s.content.clone())
        }
    }

    impl KeyFile for FakeFile {
        fn read(&self) -> io::Result<Option<String>> {
            self.with(|s| {
                if s.fail_read {
                    Err(io::Error::from(io::ErrorKind::PermissionDenied))
                } else {
                    Ok(s.content.clone())
                }
            })
        }
        fn write(&self, content: &str) -> io::Result<()> {
            self.with(|s| {
                if s.fail_write {
                    return Err(io::Error::from(io::ErrorKind::PermissionDenied));
                }
                s.content = Some(content.to_owned());
                Ok(())
            })
        }
        fn remove(&self) -> io::Result<()> {
            self.with(|s| {
                s.content = None;
                Ok(())
            })
        }
    }

    fn store(keyring: &FakeKeyring, file: &FakeFile) -> KeyStore {
        KeyStore::new(Box::new(keyring.clone()), Box::new(file.clone()))
    }

    /// A keyring that gives the stored key only once `answer` is dropped, like one waiting to
    /// be unlocked.
    struct SlowKeyring {
        keyring: FakeKeyring,
        asked: std::sync::mpsc::SyncSender<()>,
        answer: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl Keyring for SlowKeyring {
        fn available(&self) -> bool {
            self.keyring.available()
        }
        fn backend(&self) -> String {
            self.keyring.backend()
        }
        fn set(&self, secret: &str) -> Result<(), KeyringError> {
            self.keyring.set(secret)
        }
        fn get(&self) -> Result<Option<String>, KeyringError> {
            let stored = self.keyring.get();
            self.asked.send(()).unwrap();
            assert!(self.answer.lock().unwrap().recv().is_err());
            stored
        }
        fn delete(&self) -> Result<(), KeyringError> {
            self.keyring.delete()
        }
    }

    /// A keyring that removes the key only once `answer` is dropped.
    struct SlowToRemove(
        FakeKeyring,
        std::sync::mpsc::SyncSender<()>,
        Mutex<std::sync::mpsc::Receiver<()>>,
    );

    impl Keyring for SlowToRemove {
        fn available(&self) -> bool {
            self.0.available()
        }
        fn backend(&self) -> String {
            self.0.backend()
        }
        fn set(&self, secret: &str) -> Result<(), KeyringError> {
            self.0.set(secret)
        }
        fn get(&self) -> Result<Option<String>, KeyringError> {
            self.0.get()
        }
        fn delete(&self) -> Result<(), KeyringError> {
            self.1.send(()).unwrap();
            assert!(self.2.lock().unwrap().recv().is_err());
            self.0.delete()
        }
    }

    #[test]
    fn a_slow_change_holds_up_neither_the_status_nor_a_request_past_its_patience() {
        let (asked, was_asked) = std::sync::mpsc::sync_channel(1);
        let (answer, answered) = std::sync::mpsc::channel();
        let slow = SlowToRemove(FakeKeyring::new(true), asked, Mutex::new(answered));
        let store = Arc::new(KeyStore::new(Box::new(slow), Box::new(FakeFile::default())));
        store.save("sk-1");
        let changing = Arc::clone(&store);
        let clear = std::thread::spawn(move || changing.clear());
        was_asked.recv().unwrap();
        assert!(store.status().present);
        assert_eq!(store.current(NOW), Err(KeyNotRead));
        drop(answer);
        assert!(!clear.join().unwrap().present);
        assert_eq!(store.current(NOW), Ok(None));
    }

    struct Loading {
        store: Arc<KeyStore>,
        load: std::thread::JoinHandle<KeyDetails>,
        answer: std::sync::mpsc::Sender<()>,
        keyring: FakeKeyring,
        file: FakeFile,
    }

    /// A store whose load has read "stored" from the keyring and not finished yet.
    fn loading_store() -> Loading {
        let (keyring, file) = (FakeKeyring::new(true), FakeFile::default());
        store(&keyring, &file).save("stored");
        let (asked, was_asked) = std::sync::mpsc::sync_channel(1);
        let (answer, answered) = std::sync::mpsc::channel();
        let slow = SlowKeyring {
            keyring: keyring.clone(),
            asked,
            answer: Mutex::new(answered),
        };
        let store = Arc::new(KeyStore::new(Box::new(slow), Box::new(file.clone())));
        let loading = Arc::clone(&store);
        let load = std::thread::spawn(move || loading.load());
        was_asked.recv().unwrap();
        Loading {
            store,
            load,
            answer,
            keyring,
            file,
        }
    }

    #[test]
    fn a_slow_keyring_holds_up_the_key_but_not_the_status() {
        let Loading {
            store,
            load,
            answer,
            ..
        } = loading_store();
        assert!(store.status().reading);
        assert_eq!(store.current(NOW), Err(KeyNotRead));
        let waiting = Arc::clone(&store);
        let key = std::thread::spawn(move || waiting.current(Duration::from_secs(60)));
        drop(answer);
        let key = key.join().unwrap().unwrap();
        assert_eq!(key.as_ref().map(ApiKey::expose), Some("stored"));
        assert!(load.join().unwrap().present);
        assert!(store.status().present && !store.status().reading);
    }

    #[test]
    fn a_load_that_has_not_started_yet_is_already_waited_for() {
        let (keyring, file) = (FakeKeyring::new(true), FakeFile::default());
        store(&keyring, &file).save("stored");
        let store = store(&keyring, &file);
        store.expect_load();
        assert!(store.status().reading);
        assert_eq!(store.current(NOW), Err(KeyNotRead));
        assert!(store.load().present);
    }

    #[test]
    fn a_load_that_panics_does_not_leave_anyone_waiting() {
        let Loading {
            store,
            load,
            answer,
            ..
        } = loading_store();
        answer.send(()).unwrap();
        assert!(load.join().is_err());
        assert_eq!(store.current(NOW), Ok(None));
        assert!(!store.status().reading);
    }

    #[test]
    fn a_key_removed_while_the_stored_one_is_read_stays_removed() {
        let Loading {
            store,
            load,
            answer,
            ..
        } = loading_store();
        assert!(!store.clear().present);
        drop(answer);
        assert!(!load.join().unwrap().present);
        assert_eq!(store.current(NOW), Ok(None));
    }

    #[test]
    fn a_key_saved_while_the_stored_one_is_read_wins() {
        let Loading {
            store,
            load,
            answer,
            ..
        } = loading_store();
        assert!(store.save("new").present);
        drop(answer);
        assert!(load.join().unwrap().present);
        let key = store.current(NOW).unwrap();
        assert_eq!(key.as_ref().map(ApiKey::expose), Some("new"));
    }

    #[test]
    fn a_save_that_fails_during_the_load_does_not_delete_the_keyring_entry() {
        let Loading {
            store,
            load,
            answer,
            keyring,
            file,
        } = loading_store();
        file.with(|state| state.fail_write = true);
        let saved = store.save("new");
        assert_eq!(saved.storage, KeyStorage::Session);
        assert!(saved.keyring_stored);
        assert!(keyring.with(|state| state.secret.is_some()));
        drop(answer);
        load.join().unwrap();
    }

    #[test]
    fn saves_to_the_keyring_and_writes_a_marker_file() {
        let (keyring, file) = (FakeKeyring::new(true), FakeFile::default());
        let store = store(&keyring, &file);
        let details = store.save("sk-1");
        assert_eq!(details.storage, KeyStorage::Keyring);
        assert!(details.present && details.keyring_stored && details.keyring_available);
        assert_eq!(
            store.current(NOW).unwrap().as_ref().map(ApiKey::expose),
            Some("sk-1")
        );
        assert_eq!(keyring.with(|s| s.secret.clone()).as_deref(), Some("sk-1"));
        let written = file.content().unwrap();
        assert!(!written.contains("sk-1"));
        assert_eq!(parse_stored(&written).unwrap().0, StoredFormat::Keyring);
    }

    #[test]
    fn keeps_the_key_for_the_session_and_writes_nothing_when_no_keyring_is_available() {
        let (keyring, file) = (FakeKeyring::new(false), FakeFile::default());
        let store = store(&keyring, &file);
        let details = store.save("sk-1");
        assert_eq!(details.storage, KeyStorage::Session);
        assert!(details.present && !details.keyring_available && !details.keyring_stored);
        assert_eq!(file.content(), None);
    }

    #[test]
    fn removes_an_older_plain_text_key_when_the_new_one_cannot_be_stored() {
        let (keyring, file) = (FakeKeyring::new(false), FakeFile::default());
        let store = store(&keyring, &file);
        store.save("old");
        store.keep_as_plain_text();
        assert!(file.content().is_some());
        store.save("new");
        assert_eq!(file.content(), None);
        assert_eq!(
            store.current(NOW).unwrap().as_ref().map(ApiKey::expose),
            Some("new")
        );
    }

    #[test]
    fn keeps_a_stored_keyring_file_when_the_keyring_is_unavailable_and_a_key_is_saved() {
        let (keyring, file) = (FakeKeyring::new(true), FakeFile::default());
        store(&keyring, &file).save("stored");
        let before = file.content();
        keyring.with(|s| s.available = false);
        let fresh = store(&keyring, &file);
        fresh.load();
        let details = fresh.save("typed");
        assert_eq!(details.storage, KeyStorage::Session);
        assert!(details.keyring_stored);
        assert_eq!(file.content(), before);
    }

    #[test]
    fn keeps_a_stored_keyring_file_when_storing_fails_and_the_key_falls_back_to_the_session() {
        let (keyring, file) = (FakeKeyring::new(true), FakeFile::default());
        store(&keyring, &file).save("stored");
        let before = file.content();
        keyring.with(|s| s.fail_set = true);
        let fresh = store(&keyring, &file);
        let details = fresh.save("typed");
        assert_eq!(details.storage, KeyStorage::Session);
        assert_eq!(file.content(), before);
    }

    #[test]
    fn still_lets_remove_key_delete_a_keyring_file_and_entry() {
        let (keyring, file) = (FakeKeyring::new(true), FakeFile::default());
        let store = store(&keyring, &file);
        store.save("k");
        keyring.with(|s| s.available = false);
        let details = store.clear();
        assert_eq!(file.content(), None);
        assert!(!details.present && !details.keyring_stored);
        assert_eq!(details.storage, KeyStorage::None);
        assert_eq!(keyring.with(|s| s.secret.clone()), None);
    }

    #[test]
    fn falls_back_to_the_session_when_the_keyring_fails_while_storing() {
        let (keyring, file) = (FakeKeyring::new(true), FakeFile::default());
        keyring.with(|s| s.fail_set = true);
        let store = store(&keyring, &file);
        let details = store.save("k");
        assert_eq!(details.storage, KeyStorage::Session);
        assert_eq!(file.content(), None);
    }

    #[test]
    fn falls_back_when_the_file_cannot_be_written_and_leaves_no_secret_behind() {
        let (keyring, file) = (FakeKeyring::new(true), FakeFile::default());
        file.with(|s| s.fail_write = true);
        let store = store(&keyring, &file);
        assert_eq!(store.save("k").storage, KeyStorage::Session);
        assert_eq!(keyring.with(|s| s.secret.clone()), None);
    }

    #[test]
    fn replaces_the_previous_key() {
        let (keyring, file) = (FakeKeyring::new(true), FakeFile::default());
        let store = store(&keyring, &file);
        store.save("one");
        store.save("two");
        assert_eq!(
            store.current(NOW).unwrap().as_ref().map(ApiKey::expose),
            Some("two")
        );
        assert_eq!(keyring.with(|s| s.secret.clone()).as_deref(), Some("two"));
    }

    #[test]
    fn stores_the_session_key_as_plain_text_only_when_asked() {
        let (keyring, file) = (FakeKeyring::new(false), FakeFile::default());
        let store = store(&keyring, &file);
        store.save("sk-plain");
        assert_eq!(file.content(), None);
        let details = store.keep_as_plain_text();
        assert_eq!(details.storage, KeyStorage::PlainText);
        assert!(!details.keyring_stored);
        let reloaded = super::KeyStore::new(Box::new(keyring.clone()), Box::new(file.clone()));
        let loaded = reloaded.load();
        assert_eq!(loaded.storage, KeyStorage::PlainText);
        assert_eq!(
            reloaded.current(NOW).unwrap().as_ref().map(ApiKey::expose),
            Some("sk-plain")
        );
    }

    #[test]
    fn keep_as_plain_text_does_nothing_without_a_session_key_or_when_in_the_keyring() {
        let (keyring, file) = (FakeKeyring::new(true), FakeFile::default());
        let store = store(&keyring, &file);
        assert_eq!(store.keep_as_plain_text().storage, KeyStorage::None);
        assert_eq!(file.content(), None);
        store.save("k");
        let before = file.content();
        assert_eq!(store.keep_as_plain_text().storage, KeyStorage::Keyring);
        assert_eq!(file.content(), before);
    }

    #[test]
    fn reads_a_stored_key_back() {
        let (keyring, file) = (FakeKeyring::new(true), FakeFile::default());
        store(&keyring, &file).save("sk-stored");
        let fresh = store(&keyring, &file);
        let details = fresh.load();
        assert!(details.present && details.keyring_stored && !details.unreadable);
        assert_eq!(
            fresh.current(NOW).unwrap().as_ref().map(ApiKey::expose),
            Some("sk-stored")
        );
    }

    #[test]
    fn has_no_key_when_nothing_is_stored() {
        let (keyring, file) = (FakeKeyring::new(true), FakeFile::default());
        let store = store(&keyring, &file);
        let details = store.load();
        assert!(!details.present && !details.unreadable && !details.keyring_stored);
        assert_eq!(details.storage, KeyStorage::None);
        assert_eq!(store.current(NOW).unwrap(), None);
    }

    #[test]
    fn reports_an_unreadable_key_and_leaves_the_file_alone_when_the_keyring_is_gone() {
        let (keyring, file) = (FakeKeyring::new(true), FakeFile::default());
        store(&keyring, &file).save("k");
        let before = file.content();
        keyring.with(|s| s.available = false);
        let fresh = store(&keyring, &file);
        let details = fresh.load();
        assert!(details.unreadable && !details.present && details.keyring_stored);
        assert_eq!(file.content(), before);
    }

    #[test]
    fn reports_an_unreadable_key_when_the_keyring_lost_the_entry() {
        let (keyring, file) = (FakeKeyring::new(true), FakeFile::default());
        store(&keyring, &file).save("k");
        keyring.with(|s| s.secret = None);
        assert!(store(&keyring, &file).load().unreadable);
    }

    #[test]
    fn reports_an_unreadable_key_for_a_corrupt_file_or_one_with_the_wrong_shape() {
        for content in [
            "not json",
            "[]",
            r#"{"version":2,"storage":"keyring","data":"x"}"#,
            r#"{"version":1,"storage":"other","data":"x"}"#,
            r#"{"version":1,"storage":"keyring","data":1}"#,
        ] {
            let (keyring, file) = (FakeKeyring::new(true), FakeFile::default());
            file.with(|s| s.content = Some(content.into()));
            let fresh = store(&keyring, &file);
            let details = fresh.load();
            assert!(details.unreadable && !details.present, "{content}");
            assert!(!details.keyring_stored);
            assert_eq!(file.content().as_deref(), Some(content));
        }
    }

    #[test]
    fn reports_an_unreadable_key_when_the_file_cannot_be_read() {
        let (keyring, file) = (FakeKeyring::new(true), FakeFile::default());
        file.with(|s| s.fail_read = true);
        assert!(store(&keyring, &file).load().unreadable);
    }

    #[test]
    fn clears_the_unreadable_flag_once_a_new_key_is_saved() {
        let (keyring, file) = (FakeKeyring::new(true), FakeFile::default());
        file.with(|s| s.content = Some("garbage".into()));
        let store = store(&keyring, &file);
        assert!(store.load().unreadable);
        let details = store.save("fresh");
        assert!(!details.unreadable && details.present);
    }

    #[test]
    fn never_carries_the_key_in_its_status() {
        let (keyring, file) = (FakeKeyring::new(true), FakeFile::default());
        let store = store(&keyring, &file);
        store.save("sk-very-secret");
        let json = serde_json::to_string(&store.status()).unwrap();
        assert!(!json.contains("sk-very-secret"));
        assert!(json.contains("keyringStored"));
    }

    #[test]
    fn keyring_stored_is_false_for_a_plain_text_file_and_turns_false_when_plain_text_replaces_the_keyring_file()
     {
        let (keyring, file) = (FakeKeyring::new(false), FakeFile::default());
        let store = store(&keyring, &file);
        store.save("k");
        store.keep_as_plain_text();
        assert!(!store.status().keyring_stored);
    }
}
