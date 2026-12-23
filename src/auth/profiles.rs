//! The bar and session options carry only names and stable IDs. OAuth tokens
//! stay in the existing native auth file, including when the selection changes.
use super::*;

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Accounts {
    pub profiles: Vec<Profile>,
    pub current: Option<Profile>,
    saved: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountEdit {
    Add(String),
    Select(Option<Profile>),
    RemoveCurrent,
}

#[derive(Serialize, Deserialize)]
struct NamedTokens {
    #[serde(flatten)]
    profile: Profile,
    tokens: Option<StoredTokens>,
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    default: Option<StoredTokens>,
    profiles: Vec<NamedTokens>,
    selected: Option<String>,
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.trim() == name
            && name.chars().count() <= 40
            && !name.starts_with('-')
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || " ._-".contains(c))
            && name.chars().any(char::is_alphanumeric),
        "Use 1–40 letters, numbers, spaces, periods, underscores or hyphens"
    );
    ensure!(!name.eq_ignore_ascii_case("default"), "Default is reserved");
    Ok(())
}

const LOCK_RETRY_TIMEOUT: Duration = Duration::from_millis(250);
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(10);

fn validate_private_file(file: &fs::File, label: &str) -> Result<()> {
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "Expected a regular {label}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            meta.nlink() == 1
                && meta.mode() & 0o077 == 0
                && meta.uid() == rustix::process::geteuid().as_raw(),
            "{label} must be private and owned by this user (0600)"
        );
    }
    Ok(())
}

struct FileLock(fs::File);

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn acquire_lock(lock: fs::File) -> Result<FileLock> {
    let deadline = std::time::Instant::now() + LOCK_RETRY_TIMEOUT;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(FileLock(lock)),
            Err(std::fs::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    bail!("Another process is updating accounts. Try again.");
                }
                std::thread::sleep(LOCK_RETRY_INTERVAL);
            }
            Err(std::fs::TryLockError::Error(err)) => {
                return Err(err).context("Locking Freefall auth file");
            }
        }
    }
}

impl Store {
    fn read(path: &Path) -> Result<Self> {
        // Preserve the original, single-account format until a profile is added.
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum File {
            Multi(Store),
            Single(StoredTokens),
        }
        // Read and validate the same file handle. A concurrent atomic replacement
        // yields either the old snapshot or the new one.
        use std::io::Read;
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            );
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // FILE_FLAG_OPEN_REPARSE_POINT prevents following a link to credentials.
            options.custom_flags(0x0020_0000);
        }
        let mut file = match options.open(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            result => result.context("Checking Freefall auth file")?,
        };
        validate_private_file(&file, "Freefall auth file")?;
        let mut data = Vec::new();
        file.read_to_end(&mut data)
            .context("Reading Freefall auth file")?;
        let store = match serde_json::from_slice(&data).context("Invalid Freefall auth file")? {
            File::Single(tokens) => Self {
                default: Some(tokens),
                ..Self::default()
            },
            File::Multi(store) => store,
        };
        let mut ids = std::collections::HashSet::new();
        let mut names = std::collections::HashSet::new();
        for entry in &store.profiles {
            let p = &entry.profile;
            validate_name(&p.name)?;
            ensure!(
                Uuid::parse_str(&p.id).is_ok()
                    && ids.insert(&p.id)
                    && names.insert(p.name.to_lowercase()),
                "Invalid or duplicate Freefall profile"
            );
        }
        ensure!(
            store.selected.as_ref().is_none_or(|id| ids.contains(id)),
            "Saved Freefall profile is missing"
        );
        Ok(store)
    }

    fn save(&self, path: &Path) -> Result<()> {
        if self.profiles.is_empty() {
            match &self.default {
                Some(tokens) => save_private_json(path, tokens),
                None => clear_stored_tokens_at(path).map(|_| ()),
            }
        } else {
            save_private_json(path, self)
        }
    }

    // Only lock the read/modify/replace step. Browser sign-in and refresh
    // can wait for the network without holding the lock.
    fn update<T>(path: &Path, edit: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let parent = auth_directory(path)?;
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            );
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // FILE_FLAG_OPEN_REPARSE_POINT prevents following a link for the lock file.
            options.custom_flags(0x0020_0000);
        }
        let lock = options
            .open(parent.join(".auth.lock"))
            .context("Opening sign-in lock")?;
        validate_private_file(&lock, "Freefall sign-in lock")?;
        let _guard = acquire_lock(lock)?;
        let mut store = Self::read(path)?;
        let result = edit(&mut store)?;
        store.save(path)?;
        Ok(result)
    }

    fn accounts(&self) -> Accounts {
        Accounts {
            profiles: self.profiles.iter().map(|p| p.profile.clone()).collect(),
            current: self
                .profiles
                .iter()
                .find(|p| Some(&p.profile.id) == self.selected.as_ref())
                .map(|p| p.profile.clone()),
            saved: self.selected.clone(),
        }
    }

    fn slot(&mut self, profile: Option<&Profile>) -> Result<&mut Option<StoredTokens>> {
        match profile {
            None => Ok(&mut self.default),
            Some(p) => self
                .profiles
                .iter_mut()
                .find(|e| e.profile == *p)
                .map(|e| &mut e.tokens)
                .context("Profile was removed. Recheck accounts."),
        }
    }

    fn add(&mut self, profile: Profile) -> Result<()> {
        validate_name(&profile.name)?;
        ensure!(
            !self
                .profiles
                .iter()
                .any(|p| p.profile.name.to_lowercase() == profile.name.to_lowercase()),
            "An account with that name already exists"
        );
        self.profiles.push(NamedTokens {
            profile,
            tokens: None,
        });
        Ok(())
    }
}

impl Accounts {
    pub fn load(requested: Option<&str>, login: bool) -> Result<Self> {
        Self::load_at(freefall_auth_path().as_deref(), requested, login)
    }

    pub(crate) fn load_at(
        path: Option<&Path>,
        requested: Option<&str>,
        login: bool,
    ) -> Result<Self> {
        let mut accounts = path
            .map(Store::read)
            .transpose()?
            .unwrap_or_default()
            .accounts();
        if let Some(name) = requested.map(str::trim) {
            accounts.current = if name.eq_ignore_ascii_case("default") {
                None
            } else {
                validate_name(name)?;
                let existing = accounts
                    .profiles
                    .iter()
                    .find(|p| p.name.to_lowercase() == name.to_lowercase());
                // A new CLI profile is committed only after OAuth completes.
                match existing {
                    Some(p) => Some(p.clone()),
                    None if login => Some(Profile::new(name.to_string())),
                    None => bail!(
                        "Unknown account '{name}'. Add it in Settings → Account or use --login --account NAME."
                    ),
                }
            };
        }
        Ok(accounts)
    }

    pub(crate) fn edit(&self, action: AccountEdit) -> Result<Self> {
        let path = freefall_auth_path().context("Cannot locate the Freefall state directory")?;
        self.edit_at(&path, action)
    }

    pub(crate) fn edit_at(&self, path: &Path, action: AccountEdit) -> Result<Self> {
        Store::update(path, |store| {
            let latest = store.accounts();
            ensure!(
                self.profiles == latest.profiles && self.saved == latest.saved,
                "Accounts changed in another window. Recheck accounts."
            );
            store.selected = match action {
                AccountEdit::Add(name) => {
                    let p = Profile::new(name.trim().to_owned());
                    store.add(p.clone())?;
                    Some(p.id)
                }
                AccountEdit::Select(profile) => {
                    if let Some(p) = &profile {
                        ensure!(latest.profiles.contains(p), "Unknown profile");
                    }
                    profile.map(|p| p.id)
                }
                AccountEdit::RemoveCurrent => {
                    let current = self.current.as_ref().context("Cannot remove Default")?;
                    ensure!(latest.profiles.contains(current), "Unknown profile");
                    store.profiles.retain(|p| &p.profile != current);
                    None
                }
            };
            Ok(store.accounts())
        })
    }

    pub(crate) fn label(&self) -> &str {
        self.current
            .as_ref()
            .map_or("Default", |profile| &profile.name)
    }
}

impl Profile {
    fn new(name: String) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            name,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct TokenSlot<'a> {
    pub path: &'a Path,
    pub profile: Option<&'a Profile>,
}

impl TokenSlot<'_> {
    pub fn load(self) -> Result<Option<StoredTokens>> {
        Store::read(self.path)?
            .slot(self.profile)?
            .take()
            .map(normalize_tokens)
            .transpose()
    }

    pub fn save_login(self, tokens: &StoredTokens, create: bool) -> Result<()> {
        Store::update(self.path, |store| {
            if create && let Some(profile) = self.profile {
                store.add(profile.clone())?;
            }
            *store.slot(self.profile)? = Some(tokens.clone());
            Ok(())
        })
    }

    pub fn save_refresh(self, previous: &StoredTokens, next: &StoredTokens) -> Result<()> {
        Store::update(self.path, |store| {
            let slot = store.slot(self.profile)?;
            ensure!(
                slot.as_ref().is_some_and(|s| {
                    s.refresh_token.trim() == previous.refresh_token.trim()
                        && s.access_token.trim() == previous.access_token.trim()
                }),
                "Account changed during token refresh. Please reconnect."
            );
            *slot = Some(next.clone());
            Ok(())
        })
    }

    pub fn sign_out(self) -> Result<bool> {
        Store::update(self.path, |store| {
            Ok(store.slot(self.profile)?.take().is_some())
        })
    }
}
