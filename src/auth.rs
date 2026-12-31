//! Claude credentials are never placed on the daemon wire. Both launch
//! paths use the same non-secret binding and the same per-invocation policy.
use crate::names::APP;
use crate::{
    profiles::{AuthSource, Binding, DEFAULT},
    terminal::SpawnOptions,
};
use security_framework::passwords::{
    delete_generic_password, get_generic_password, set_generic_password,
};
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{IsTerminal, Write},
    os::unix::{
        fs::{symlink, DirBuilderExt, MetadataExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, PoisonError,
    },
};
use zeroize::Zeroizing;

const SERVICE: &str = concat!("com.faberline.", crate::names::cli!(), ".claude-api");
pub(crate) const CONFLICTS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_PROFILE",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_GATEWAY",
    "CLAUDE_CODE_CUSTOM_OAUTH_URL",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_OAUTH_SCOPES",
    "CLAUDE_CODE_HOST_AUTH_ENV_VAR",
    "CLAUDE_CODE_HOST_GATEWAY_LINEAGE",
    "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
    "CLAUDE_CODE_PROJECT_DIR_NAME",
    "CLAUDE_CONFIG_DIR",
];

/// Whether a profile tab must not inherit the variable `name`: all of
/// `ANTHROPIC_*` (the model choice too) and the other names in [`CONFLICTS`].
pub(crate) fn conflicts(name: &OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b"ANTHROPIC_") || CONFLICTS.iter().any(|v| name == *v)
}

/// The inherited variables that a profile tab drops.
pub(crate) fn inherited_conflicts() -> impl Iterator<Item = OsString> {
    std::env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| conflicts(name))
        .chain(CONFLICTS.iter().map(OsString::from))
}

/// Whether the saved workspaces still list the profile `id`. A file that is
/// not there or cannot be read lists nothing.
fn profile_listed(home: &Path, id: &str) -> bool {
    let data = home
        .join("Library/Application Support")
        .join(crate::instance_name());
    ["workspaces.json", "hive-preview-workspaces.json"]
        .iter()
        .filter_map(|name| fs::read(data.join(name)).ok())
        .filter_map(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .any(|saved| {
            std::iter::once(&saved)
                .chain(saved["inactive"].as_array().into_iter().flatten())
                .any(|desk| desk["profile"]["id"] == id)
        })
}

pub(crate) fn binary() -> Result<PathBuf, String> {
    let path = crate::hive::config::Provider::Claude.installed_path();
    if path.is_file() {
        Ok(path)
    } else {
        Err("Install Claude Code in ~/.local/bin or /opt/homebrew/bin.".into())
    }
}
fn private_dir(dir: &Path) -> Result<(), String> {
    // SAFETY: geteuid has no preconditions.
    private_dir_of(dir, unsafe { libc::geteuid() })
}
/// Creates `dir` for the user `uid` only, or makes it so again.
fn private_dir_of(dir: &Path, uid: u32) -> Result<(), String> {
    if dir.is_symlink() {
        return Err("Refusing symlink in profile path".into());
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| e.to_string())?;
    let found = fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    if found.uid() != uid {
        return Err(format!(
            "Refusing a profile folder of another user: {}",
            dir.display()
        ));
    }
    if found.permissions().mode() & 0o777 != 0o700 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    }
    Ok(())
}
trait Keychain {
    fn read(&self, id: &str) -> Result<Zeroizing<Vec<u8>>, String>;
    fn save(&self, id: &str, key: &[u8]) -> Result<(), String>;
    fn remove(&self, id: &str) -> Result<(), String>;
}
struct SystemKeychain;
impl Keychain for SystemKeychain {
    fn read(&self, id: &str) -> Result<Zeroizing<Vec<u8>>, String> {
        get_generic_password(SERVICE, id)
            .map(Zeroizing::new)
            .map_err(|_| {
                "API key unavailable. Check Keychain or add a key in Profile settings.".into()
            })
    }
    fn save(&self, id: &str, key: &[u8]) -> Result<(), String> {
        set_generic_password(SERVICE, id, key).map_err(|_| "Unable to save to Keychain".into())
    }
    fn remove(&self, id: &str) -> Result<(), String> {
        delete_generic_password(SERVICE, id)
            .map_err(|_| "Unable to remove key from Keychain".into())
    }
}
fn link_cli(bin: &Path, name: &str) -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|e| e.to_string())?;
    let link = bin.join(name);
    put_link(&exe, &link).map_err(|e| e.to_string())?;
    Ok(link)
}

/// Makes `link` point to `target`. Never replaces anything but a symlink.
///
/// Shells of one profile can start at the same time, also in two processes, so
/// the link is made under a name of this call alone and renamed into place: it
/// is there at all times.
fn put_link(target: &Path, link: &Path) -> std::io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    // One writer at a time in this process, so that a link that is right stays:
    // on macOS, reading one while it is replaced can answer with `EINVAL`.
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    if fs::read_link(link).ok().as_deref() == Some(target) {
        return Ok(());
    }
    if fs::symlink_metadata(link).is_ok_and(|found| !found.is_symlink()) {
        return Err(std::io::Error::from_raw_os_error(libc::EEXIST));
    }
    let mut name = std::ffi::OsString::from(".");
    name.push(link.file_name().unwrap_or_default());
    name.push(format!(
        ".{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let fresh = link.with_file_name(name);
    symlink(target, &fresh)?;
    fs::rename(&fresh, link).inspect_err(|_| {
        let _ = fs::remove_file(&fresh);
    })
}

/// Other shells have no shim directory. Without this, `rusterm` in a Preview
/// tab would find the stable CLI first.
fn link_preview_cli(home: &Path, opts: &mut SpawnOptions) -> Result<(), String> {
    let bin = home.join(concat!(".", crate::names::cli!(), "/preview-bin"));
    private_dir(&bin)?;
    link_cli(&bin, crate::names::CLI)?;
    link_cli(&bin, crate::names::CLI_PREVIEW)?;
    let path = opts
        .env
        .iter()
        .rev()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.clone())
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(bin.clone()).chain(std::env::split_paths(&path).filter(|p| p != &bin)),
    )
    .map_err(|e| e.to_string())?;
    opts.env.push(("PATH".into(), path));
    Ok(())
}

impl Binding {
    pub fn from_env() -> Result<Self, String> {
        let Ok(profile_id) = std::env::var(crate::names::var!("PROFILE_ID")) else {
            return Ok(Self::default());
        };
        let auth_source = match std::env::var(crate::names::var!("AUTH_SOURCE")).as_deref() {
            Ok("api_key") => AuthSource::ApiKey,
            Ok("oauth") => AuthSource::OAuth,
            Ok("native") => AuthSource::Native,
            _ => return Err("Missing Claude authentication source".into()),
        };
        let binding = Self {
            profile_id,
            auth_source,
        };
        binding
            .valid()
            .then_some(binding)
            .ok_or_else(|| "Invalid profile binding".into())
    }

    pub(crate) fn ensure_config(&self) -> Result<PathBuf, String> {
        let dir = self
            .directory()
            .filter(|p| p.is_absolute())
            .ok_or("Invalid profile directory")?;
        if self.profile_id != DEFAULT {
            for d in dir
                .ancestors()
                .take(4)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
            {
                private_dir(d)?;
            }
        }
        Ok(dir)
    }

    pub(crate) fn prepare_shell(&self, opts: &mut SpawnOptions) -> Result<(), String> {
        if !self.valid() {
            return Err("Invalid session profile".into());
        }
        opts.env.retain(|(k, _)| {
            k != crate::names::var!("PROFILE_ID")
                && k != crate::names::var!("AUTH_SOURCE")
                && k != "CLAUDE_CONFIG_DIR"
                && (self.auth_source == AuthSource::Native || !conflicts(k))
        });
        opts.env.push((
            crate::names::var!("PROFILE_ID").into(),
            self.profile_id.clone().into(),
        ));
        opts.env.push((
            crate::names::var!("AUTH_SOURCE").into(),
            match self.auth_source {
                AuthSource::Native => "native",
                AuthSource::OAuth => "oauth",
                AuthSource::ApiKey => "api_key",
            }
            .into(),
        ));
        if self.auth_source == AuthSource::Native {
            if crate::instance_name() == crate::names::CLI_PREVIEW {
                let bin = crate::rush_bridge::default_dirs()
                    .ok_or("HOME unavailable")?
                    .shims();
                if opts
                    .env
                    .iter()
                    .any(|(k, v)| k == "RUSH_SHIM_DIR" && Path::new(v) == bin)
                {
                    link_cli(&bin, crate::names::CLI)?;
                } else {
                    let home = std::env::var_os("HOME").ok_or("HOME unavailable")?;
                    link_preview_cli(Path::new(&home), opts)?;
                }
            }
            return Ok(());
        }
        let dir = self.ensure_config()?;
        let bin = dir.with_file_name("bin");
        private_dir(&bin)?;
        if crate::instance_name() == crate::names::CLI_PREVIEW {
            link_cli(&bin, crate::names::CLI)?;
        }
        // A PATH shim also covers 'claude' typed after the login shell has
        // read its startup files. Never replace another program or a file.
        let link = link_cli(&bin, "claude")?;
        let path = opts
            .env
            .iter()
            .rev()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v.clone())
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_default();
        // Rush prepends ~/.local/bin during login, ahead of incoming PATH.
        // Pin our private directory in the normal Rush shim slot and preserve
        // the four shell shims there. Do not mutate a shared shim directory.
        let mut rush_dir = None;
        if crate::rush_bridge::is_rush_program(&opts.program) {
            if let Some((_, dir)) = opts.env.iter_mut().find(|(k, _)| k == "RUSH_SHIM_DIR") {
                rush_dir = Some(PathBuf::from(&*dir));
                for name in ["sh", "bash", "zsh", "rush-agent"] {
                    put_link(&opts.program, &bin.join(name)).map_err(|e| e.to_string())?;
                }
                *dir = bin.clone().into_os_string();
            } else {
                opts.env
                    .push(("RUSH_SHIM_DIR".into(), bin.clone().into_os_string()))
            }
        }
        opts.env
            .push((crate::names::var!("CLAUDE").into(), link.into_os_string()));
        let path = std::env::join_paths(std::iter::once(bin.clone()).chain(
            std::env::split_paths(&path).filter(|p| Some(p) != rush_dir.as_ref() && p != &bin),
        ))
        .map_err(|e| e.to_string())?;
        opts.env.push(("PATH".into(), path));
        opts.env
            .push(("CLAUDE_CONFIG_DIR".into(), dir.into_os_string()));
        Ok(())
    }

    /// The configuration folder of this custom profile under each name that
    /// it has had, as far as `home` goes.
    pub(crate) fn folders(&self, home: &Path) -> Vec<PathBuf> {
        use crate::names::{CLI, NEW, OLD};
        let mut folders = Vec::new();
        for name in [CLI, OLD.cli, NEW.cli] {
            let folder = home.join(format!(".{name}/profiles/{}/claude", self.profile_id));
            if !folders.contains(&folder) {
                folders.push(folder);
            }
        }
        folders
    }

    /// Use only a reference to the key. Never persist the helper in the
    /// shared settings file, where it would also take precedence over OAuth.
    pub(crate) fn configure(&self, cmd: &mut Command) -> Result<(), String> {
        self.configure_with(cmd, None)
    }

    /// [`Self::configure`] with the status line that Rusterm gives Claude.
    fn configure_with(
        &self,
        cmd: &mut Command,
        status_line: Option<serde_json::Value>,
    ) -> Result<(), String> {
        if !self.valid() {
            return Err("Invalid profile binding".into());
        }
        cmd.env_remove("CLAUDE_CONFIG_DIR");
        if self.auth_source == AuthSource::Native {
            return Ok(());
        }
        // This is the last step before `claude`, so it also drops what a shell
        // startup file set again.
        let set: Vec<_> = cmd
            .get_envs()
            .map(|(name, _)| name.to_owned())
            .filter(|name| conflicts(name))
            .collect();
        for key in inherited_conflicts().chain(set) {
            cmd.env_remove(key);
        }
        cmd.env("CLAUDE_CONFIG_DIR", self.ensure_config()?);
        if let Some(settings) = self.settings_argument(status_line)? {
            cmd.args(["--settings", &settings]);
        }
        Ok(())
    }

    /// The value of the `--settings` that Rusterm gives `claude` for this
    /// profile, if any.
    pub(crate) fn settings_argument(
        &self,
        status_line: Option<serde_json::Value>,
    ) -> Result<Option<String>, String> {
        // Claude takes one `--settings`, so all of them are in one.
        let mut settings = serde_json::Map::new();
        if let Some(line) = status_line {
            settings.insert("statusLine".into(), line);
        }
        if self.auth_source == AuthSource::ApiKey {
            let exe = std::env::current_exe()
                .and_then(fs::canonicalize)
                .map_err(|e| e.to_string())?;
            let quoted = exe
                .to_str()
                .ok_or(concat!(
                    "Invalid ",
                    crate::names::app!(),
                    " executable path"
                ))?
                .replace('\'', "'\\''");
            let helper = format!("exec '{quoted}' __claude-key {}", self.profile_id);
            settings.insert("apiKeyHelper".into(), helper.into());
            settings.insert(
                "env".into(),
                serde_json::json!({"ANTHROPIC_BASE_URL":"https://api.anthropic.com"}),
            );
        }
        Ok((!settings.is_empty()).then(|| serde_json::Value::Object(settings).to_string()))
    }

    pub(crate) fn login_options(&self) -> Result<SpawnOptions, String> {
        let dir = self.ensure_config()?;
        let mut opts = SpawnOptions::new(
            binary()?,
            std::env::var_os("HOME").ok_or("HOME unavailable")?,
        )
        .args(["auth", "login"]);
        if self.profile_id != DEFAULT {
            opts = opts.env("CLAUDE_CONFIG_DIR", dir);
        }
        Ok(opts.env(crate::names::var!("AUTH_SOURCE"), "oauth"))
    }

    fn key(&self) -> Result<Zeroizing<Vec<u8>>, String> {
        self.read_key(&SystemKeychain)
    }
    fn read_key(&self, keychain: &impl Keychain) -> Result<Zeroizing<Vec<u8>>, String> {
        if !self.valid() || self.auth_source != AuthSource::ApiKey {
            return Err("Invalid API key reference".into());
        }
        keychain.read(&self.profile_id)
    }
    pub(crate) fn require_key(&self) -> Result<(), String> {
        if self.auth_source == AuthSource::ApiKey {
            drop(self.key()?);
        }
        Ok(())
    }
    pub(crate) fn check_status(&self, bytes: &[u8]) -> Result<(), String> {
        let value: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|_| "Claude did not return a login status")?;
        if value["loggedIn"] != true {
            return Err("Sign in to Claude Code first.".into());
        }
        let method = value["authMethod"].as_str();
        let matches = match self.auth_source {
            AuthSource::Native => true,
            AuthSource::OAuth => method == Some("claude.ai"),
            AuthSource::ApiKey => method == Some("api_key_helper"),
        };
        if !matches
            || self
                .directory()
                .as_deref()
                .zip(value["configDirectory"].as_str())
                .is_some_and(|(expected, dir)| Path::new(dir) != expected)
        {
            return Err("Claude authentication differs from this tab. Check managed settings and credentials.".into());
        }
        Ok(())
    }
    fn run_auth(&self, bin: &Path, dir: &Path, args: &[&str]) -> Result<String, String> {
        let mut cmd = Command::new(bin);
        self.configure(&mut cmd)?;
        cmd.current_dir(dir).args(args);
        let data = crate::hive::process::run(
            &mut cmd,
            &[],
            std::time::Duration::from_secs(12),
            &std::sync::atomic::AtomicBool::new(false),
            |_, _| {},
        )?;
        if !data.status.success() {
            return Err("Claude login unavailable. Check your profile.".into());
        }
        Ok(data.stdout)
    }
    pub(crate) fn probe(&self, bin: &Path, dir: &Path) -> Result<(), String> {
        self.require_key()?;
        let status = self.run_auth(bin, dir, &["auth", "status", "--json"])?;
        self.check_status(status.as_bytes())
    }
}

pub(crate) enum Job {
    Check,
    Logout,
    Save(Zeroizing<String>),
    Remove,
}
impl Job {
    pub fn execute(self, b: &Binding) -> Result<&'static str, String> {
        self.execute_with(b, &SystemKeychain, Path::new("/usr/bin/curl"))
    }
    fn execute_with(
        self,
        b: &Binding,
        keychain: &impl Keychain,
        verifier: &Path,
    ) -> Result<&'static str, String> {
        match self {
            Self::Save(key) => {
                if b.profile_id == DEFAULT || !b.valid() {
                    return Err("Use a custom profile for API keys".into());
                }
                verify_key(key.trim(), verifier)?;
                keychain.save(&b.profile_id, key.trim().as_bytes())?;
                Ok("API key verified and saved")
            }
            Self::Remove => {
                if b.profile_id == DEFAULT || !b.valid() {
                    return Err("Invalid key reference".into());
                }
                keychain.remove(&b.profile_id)?;
                Ok("API key removed")
            }
            Self::Check => {
                b.probe(
                    &binary()?,
                    &PathBuf::from(std::env::var_os("HOME").ok_or("HOME unavailable")?),
                )?;
                Ok("Claude sign-in confirmed")
            }
            Self::Logout => {
                let home = std::env::var_os("HOME").ok_or("HOME unavailable")?;
                b.run_auth(&binary()?, Path::new(&home), &["auth", "logout"])
                    .map_err(|_| "Claude could not sign out")?;
                Ok("Signed out of Claude Code")
            }
        }
    }
}

fn verify_key(key: &str, verifier: &Path) -> Result<(), String> {
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("Enter one API key without spaces or line breaks.".into());
    }
    // Send headers on a private pipe, disable curlrc and redirects. No model
    // is invoked and neither headers nor server response are logged.
    let mut child = Command::new(verifier)
        .env_clear()
        .args([
            "-q",
            "--silent",
            "--fail",
            "--max-time",
            "12",
            "--output",
            "/dev/null",
            "--write-out",
            "%{http_code}",
            "--header",
            "@-",
            "https://api.anthropic.com/v1/models?limit=1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(mut input) = child.stdin.take() {
        let _ = writeln!(input, "anthropic-version: 2023-06-01\nx-api-key: {key}");
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if out.status.success() && out.stdout == b"200" {
        Ok(())
    } else {
        Err("Cannot verify Anthropic key. Check access and network.".into())
    }
}

/// The native secure field keeps the value out of the DOM, recorder, debug
/// protocol and reactive model. Only its owning background job receives it.
pub(crate) fn prompt_key() -> Option<Zeroizing<String>> {
    use objc2::MainThreadOnly;
    use objc2_app_kit::{NSAlert, NSAlertFirstButtonReturn, NSSecureTextField};
    use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString};
    let mt = MainThreadMarker::new()?;
    let alert = NSAlert::new(mt);
    alert.setMessageText(&NSString::from_str("Anthropic API key"));
    alert.setInformativeText(&NSString::from_str(
        "Verify at api.anthropic.com and store in the macOS Keychain for this profile.",
    ));
    let input = NSSecureTextField::initWithFrame(
        NSSecureTextField::alloc(mt),
        NSRect::new(NSPoint::new(0., 0.), NSSize::new(308., 28.)),
    );
    alert.setAccessoryView(Some(&input));
    alert.window().setInitialFirstResponder(Some(&input));
    alert.addButtonWithTitle(&NSString::from_str("Verify & Save"));
    alert.addButtonWithTitle(&NSString::from_str("Cancel"));
    (alert.runModal() == NSAlertFirstButtonReturn)
        .then(|| Zeroizing::new(input.stringValue().to_string()))
}

fn launch() -> Result<(), String> {
    let binding = Binding::from_env()?;
    if binding.auth_source == AuthSource::Native {
        return Err("Missing custom Claude profile".into());
    }
    let executable = binary()?;
    if fs::canonicalize(&executable).ok() == std::env::current_exe().ok() {
        return Err("Invalid Claude executable".into());
    }
    let mut args: Vec<_> = std::env::args_os().skip(1).collect();
    let mut cmd = Command::new(&executable);
    if args.first().is_some_and(|a| a == "auth") && args.get(1).is_some_and(|a| a == "status") {
        binding.require_key()?;
        binding.configure(&mut cmd)?;
    } else if args
        .first()
        .is_some_and(|a| a == "auth" || a == "--version" || a == "--help" || a == "-v" || a == "-h")
    {
        let mut login = binding.clone();
        login.auth_source = AuthSource::OAuth;
        login.configure(&mut cmd)?;
    } else {
        let status_line = take_status_line(&mut args);
        if args.iter().any(|a| {
            a == "--settings"
                || a.to_string_lossy().starts_with("--settings=")
                || a == "--allow-account-switch"
                || a == "--bare"
        }) {
            return Err(
                "Conflicting Claude options. Use profile settings to select authentication.".into(),
            );
        }
        binding.probe(
            &executable,
            &std::env::current_dir().map_err(|e| e.to_string())?,
        )?;
        binding.configure_with(&mut cmd, status_line)?;
        let given = std::env::var_os("CLAUDE_CONFIG_DIR");
        let home = std::env::var_os("HOME").unwrap_or_default();
        if let Some(folder) = attach_folder(&binding, &args, given, Path::new(&home)) {
            cmd.env("CLAUDE_CONFIG_DIR", folder);
        }
    }
    Err(cmd.args(args).exec().to_string())
}

/// The configuration folder that `claude attach` keeps, when the line of a
/// notice gave one (#281).
/// Only a folder that the profile has had is kept, as a job can still run in
/// an older one. Any other command gets the folder of the profile.
fn attach_folder(
    binding: &Binding,
    args: &[OsString],
    given: Option<OsString>,
    home: &Path,
) -> Option<PathBuf> {
    args.first().filter(|first| *first == "attach")?;
    let given = PathBuf::from(given?);
    let known = binding.folders(home);
    known.contains(&given).then_some(given)
}

/// Takes the first `--settings` out of `args` when Rusterm made it: a status
/// line and nothing else, which cannot choose an account. Any other stays, to
/// be refused.
fn take_status_line(args: &mut Vec<OsString>) -> Option<serde_json::Value> {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let at = args[..end].iter().position(|a| a == "--settings")?;
    let text = args[..end].get(at + 1)?.to_str()?;
    let mut settings: serde_json::Value = serde_json::from_str(text).ok()?;
    // Not the same for a key that is there twice, for example.
    let written = settings.to_string();
    if written != text || settings.as_object()?.len() != 1 {
        return None;
    }
    let line = settings.get_mut("statusLine")?.take();
    if !line.is_object() {
        return None;
    }
    args.drain(at..at + 2);
    Some(line)
}

// The helper must be invoked directly by the official CLI, through a pipe.
// Do not turn the Rusterm CLI into an unrestricted credential export command.
fn helper_parent() -> bool {
    use std::os::unix::ffi::OsStrExt;
    let mut path = [0u8; 4096];
    // SAFETY: the buffer remains live and its actual byte size is supplied.
    let len =
        unsafe { libc::proc_pidpath(libc::getppid(), path.as_mut_ptr().cast(), path.len() as u32) };
    if len <= 0 {
        return false;
    }
    let parent = Path::new(OsStr::from_bytes(&path[..len as usize]));
    binary()
        .ok()
        .and_then(|p| fs::canonicalize(p).ok())
        .is_some_and(|current| same_install(&current, parent))
}

/// A running CLI keeps its old path after an update moves the symlink. Accept
/// another version of the same installation, and nothing else:
/// `…/claude/versions/<v>` natively or `…/Caskroom/<cask>/<v>/claude`.
fn same_install(current: &Path, parent: &Path) -> bool {
    if current == parent {
        return true;
    }
    let versions = current.parent().filter(|d| d.ends_with("claude/versions"));
    if versions.is_some() {
        return parent.parent() == versions;
    }
    let cask = |p: &Path| p.parent().and_then(Path::parent).map(Path::to_path_buf);
    cask(current).is_some_and(|dir| {
        dir.parent().is_some_and(|d| d.ends_with("Caskroom"))
            && cask(parent).as_ref() == Some(&dir)
            && current.file_name() == parent.file_name()
    })
}

pub fn entry() -> Option<ExitCode> {
    let mut args = std::env::args_os();
    let exe = args.next()?;
    let result = if Path::new(&exe).file_name() == Some(OsStr::new("claude")) {
        launch()
    } else if args.next()?.as_os_str() == "__claude-key" {
        let Some(profile_id) = args.next().and_then(|a| a.into_string().ok()) else {
            return Some(ExitCode::FAILURE);
        };
        let b = Binding {
            profile_id,
            auth_source: AuthSource::ApiKey,
        };
        if !b.valid()
            || std::env::var("ANTHROPIC_BASE_URL").as_deref() != Ok("https://api.anthropic.com")
            || b.directory().as_deref()
                != std::env::var_os("CLAUDE_CONFIG_DIR")
                    .as_deref()
                    .map(Path::new)
            || !std::env::var_os("HOME")
                .is_some_and(|home| profile_listed(Path::new(&home), &b.profile_id))
            || !helper_parent()
            || std::io::stdout().is_terminal()
            || args.next().is_some()
        {
            return Some(ExitCode::FAILURE);
        }
        b.key().and_then(|key| {
            std::io::stdout()
                .write_all(&key)
                .map_err(|_| "Credential pipe closed".into())
        })
    } else {
        return None;
    };
    Some(match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("{APP}: {msg}");
            ExitCode::FAILURE
        }
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_keychain_service_is_pinned() {
        assert_eq!(super::SERVICE, "com.faberline.rusterm.claude-api");
    }

    use super::*;
    use crate::home::Alone;
    use std::cell::RefCell;
    #[derive(Default)]
    struct TestChain(RefCell<Option<(String, Vec<u8>)>>);
    impl Keychain for TestChain {
        fn read(&self, id: &str) -> Result<Zeroizing<Vec<u8>>, String> {
            self.0
                .borrow()
                .as_ref()
                .filter(|(owner, _)| owner == id)
                .map(|(_, bytes)| Zeroizing::new(bytes.clone()))
                .ok_or("locked".into())
        }
        fn save(&self, id: &str, key: &[u8]) -> Result<(), String> {
            self.0.replace(Some((id.into(), key.into())));
            Ok(())
        }
        fn remove(&self, id: &str) -> Result<(), String> {
            self.read(id)?;
            self.0.take();
            Ok(())
        }
    }
    fn sample(method: AuthSource) -> Binding {
        Binding {
            profile_id: "0123456789abcdef0123456789abcdef".into(),
            auth_source: method,
        }
    }
    #[test]
    fn only_verified_keys_replace_previous_values_and_only_via_stdin() {
        let folder =
            std::env::temp_dir().join(format!("rusterm-fake-verify-{}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        let script = folder.join("http");
        fs::write(
            &script,
            r#"#!/bin/sh
case "$*" in *fixture*) exit 11;; esac
case "$*" in *https://api.anthropic.com/v1/models*) ;; *) exit 12 ;; esac
read -r version
read -r key
if [ "$key" = "x-api-key: fixture" ]; then printf 200; else printf 401; fi
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let store = TestChain::default();
        let b = sample(AuthSource::ApiKey);
        let other = Binding {
            profile_id: "a".repeat(32),
            auth_source: AuthSource::ApiKey,
        };
        let save = |value: &str| {
            Job::Save(Zeroizing::new(value.to_owned())).execute_with(&b, &store, &script)
        };
        assert!(b.read_key(&store).is_err());
        save(" fixture ").unwrap();
        for bad in ["", "a b", "a\nb", "wrong"] {
            assert!(save(bad).is_err())
        }
        assert_eq!(b.read_key(&store).unwrap().as_slice(), b"fixture");
        assert!(other.read_key(&store).is_err());
        assert!(Binding::default().read_key(&store).is_err());
        assert!(Job::Remove
            .execute_with(&Binding::default(), &store, &script)
            .is_err());
        assert!(Job::Save(Zeroizing::new("fixture".into()))
            .execute_with(&Binding::default(), &store, &script)
            .is_err());
        Job::Remove.execute_with(&b, &store, &script).unwrap();
        assert!(b.read_key(&store).is_err());
        fs::remove_dir_all(folder).unwrap();
    }
    #[test]
    fn an_updated_cli_keeps_its_key_and_other_programs_get_none() {
        let same = |a: &str, b: &str| same_install(Path::new(a), Path::new(b));
        let native = "/Users/a/.local/share/claude/versions";
        assert!(same(
            &format!("{native}/2.1.353"),
            &format!("{native}/2.1.352")
        ));
        assert!(!same(&format!("{native}/2.1.353"), "/usr/bin/python3"));
        assert!(!same(
            &format!("{native}/2.1.353"),
            &format!("{native}/x/claude")
        ));
        let cask = "/opt/homebrew/Caskroom/claude-code";
        assert!(same(
            &format!("{cask}/2/claude"),
            &format!("{cask}/1/claude")
        ));
        assert!(!same(
            &format!("{cask}/2/claude"),
            &format!("{cask}/1/other")
        ));
        assert!(!same("/usr/local/bin/claude", "/usr/local/bin/other"));
        assert!(!same("/a/b/c/claude", "/a/b/d/claude"));
    }

    #[test]
    fn preview_tabs_without_rush_find_their_own_cli_first() {
        let home = std::env::temp_dir().join(format!("rusterm-preview-bin-{}", std::process::id()));
        fs::create_dir(&home).unwrap();
        let mut opts = SpawnOptions::new("/bin/zsh", "/").env("PATH", "/a:/b");
        link_preview_cli(&home, &mut opts).unwrap();
        link_preview_cli(&home, &mut opts).unwrap();
        let bin = home.join(".rusterm/preview-bin");
        let (_, path) = opts.env.iter().rfind(|(k, _)| k == "PATH").unwrap();
        let dirs: Vec<_> = std::env::split_paths(path).collect();
        assert_eq!(dirs, [bin.clone(), "/a".into(), "/b".into()]);
        for name in ["rusterm", "rusterm-preview"] {
            assert_eq!(
                fs::canonicalize(bin.join(name)).unwrap(),
                fs::canonicalize(std::env::current_exe().unwrap()).unwrap()
            );
        }
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn credential_types_never_fall_through() {
        for (method, expected) in [
            (AuthSource::OAuth, "claude.ai"),
            (AuthSource::ApiKey, "api_key_helper"),
        ] {
            let b = sample(method);
            assert!(b.check_status(b"{}").is_err());
            assert!(b.check_status(b"no-json").is_err());
            for auth in [
                "claude.ai",
                "api_key_helper",
                "api_key",
                "third_party",
                "oauth_token",
            ] {
                let mut status = serde_json::json!({"loggedIn":true,"authMethod":auth,"configDirectory":b.directory()});
                assert_eq!(
                    b.check_status(status.to_string().as_bytes()).is_ok(),
                    expected == auth
                );
                status["configDirectory"] = serde_json::json!("/unrelated");
                assert!(b.check_status(status.to_string().as_bytes()).is_err());
            }
        }
        let mut b = sample(AuthSource::ApiKey);
        b.profile_id = "../work".into();
        assert!(b
            .prepare_shell(&mut SpawnOptions::new("/bin/sh", "/"))
            .is_err());
        assert!(b.configure(&mut Command::new("claude")).is_err());
        assert!(!helper_parent());
    }

    #[test]
    fn profile_tabs_start_with_a_clean_anthropic_environment() {
        const NAMES: [&str; 4] = [
            "ANTHROPIC_CUSTOM_HEADERS",
            "ANTHROPIC_UNIX_SOCKET",
            "ANTHROPIC_SMALL_FAST_MODEL",
            "CLAUDE_CODE_USE_GATEWAY",
        ];
        if std::env::var_os("RUSTERM_CLEAN_ENV_CHILD").is_none() {
            let dir =
                std::env::temp_dir().join(format!("rusterm-clean-env-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.alone()
                .env("HOME", &dir)
                .env("RUSTERM_CLEAN_ENV_CHILD", "yes")
                .env("PATH", "/usr/bin:/bin")
                .envs(NAMES.map(|name| (name, "fixture")));
            if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
                cmd.env("LLVM_PROFILE_FILE", profile);
            }
            let out = cmd
                .args([
                    "--exact",
                    "auth::tests::profile_tabs_start_with_a_clean_anthropic_environment",
                ])
                .output()
                .unwrap();
            fs::remove_dir_all(dir).unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stdout)
            );
            return;
        }
        let removed =
            |cmd: &Command, name: &str| cmd.get_envs().any(|(k, v)| k == name && v.is_none());
        for source in [AuthSource::OAuth, AuthSource::ApiKey] {
            let binding = sample(source);
            let mut cmd = Command::new("claude");
            // Set again on the command itself, as a shell startup file does.
            cmd.env("ANTHROPIC_MODEL", "fixture");
            binding.configure(&mut cmd).unwrap();
            for name in NAMES.iter().chain(&["ANTHROPIC_MODEL"]) {
                assert!(removed(&cmd, name), "{name}");
            }
            let mut opts = SpawnOptions::new("/bin/sh", "/")
                .env("ANTHROPIC_MODEL", "fixture")
                .env("CLAUDE_CODE_USE_ANTHROPIC_AWS", "1");
            binding.prepare_shell(&mut opts).unwrap();
            assert!(!opts.env.iter().any(|(_, v)| v == "fixture" || v == "1"));
        }
        let mut cmd = Command::new("claude");
        Binding::default().configure(&mut cmd).unwrap();
        assert!(!NAMES.iter().any(|name| removed(&cmd, name)));
        let mut opts = SpawnOptions::new("/bin/sh", "/").env("ANTHROPIC_MODEL", "fixture");
        Binding::default().prepare_shell(&mut opts).unwrap();
        assert!(opts.env.iter().any(|(_, v)| v == "fixture"));
    }

    #[test]
    fn a_profile_folder_is_private_again_and_belongs_to_the_user() {
        let root = std::env::temp_dir().join(format!("rusterm-private-{}", std::process::id()));
        let dir = root.join("profile");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        private_dir(&dir).unwrap();
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        // SAFETY: geteuid has no preconditions.
        let other = unsafe { libc::geteuid() } + 1;
        assert!(private_dir_of(&dir, other)
            .unwrap_err()
            .contains("another user"));
        let link = root.join("link");
        symlink(&dir, &link).unwrap();
        assert!(private_dir(&link).unwrap_err().contains("symlink"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_key_is_given_only_for_a_profile_that_is_still_listed() {
        let home = std::env::temp_dir().join(format!("rusterm-listed-{}", std::process::id()));
        let id = sample(AuthSource::ApiKey).profile_id;
        assert!(!profile_listed(&home, &id), "no list");
        let data = home
            .join("Library/Application Support")
            .join(crate::instance_name());
        fs::create_dir_all(&data).unwrap();
        let file = data.join("workspaces.json");
        let entry = serde_json::json!({ "profile": { "id": id } });
        fs::write(&file, entry.to_string()).unwrap();
        assert!(profile_listed(&home, &id), "selected");
        fs::write(
            &file,
            serde_json::json!({ "inactive": [entry] }).to_string(),
        )
        .unwrap();
        assert!(profile_listed(&home, &id), "not selected");
        fs::write(&file, serde_json::json!({ "inactive": [] }).to_string()).unwrap();
        assert!(!profile_listed(&home, &id), "removed");
        fs::write(&file, "not json").unwrap();
        assert!(!profile_listed(&home, &id), "unreadable");
        fs::remove_dir_all(home).unwrap();
    }

    /// Only one `--settings` counts for Claude. Part of the test below, which has
    /// a home folder of its own.
    fn an_api_key_profile_has_one_settings_argument(api: &Binding, oauth: &Binding) {
        let line = serde_json::json!({"type":"command","command":"tap"});
        for (binding, helper) in [(api, true), (oauth, false)] {
            let mut cmd = Command::new("claude");
            binding
                .configure_with(&mut cmd, Some(line.clone()))
                .unwrap();
            let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
            assert_eq!(args.len(), 2, "{args:?}");
            assert_eq!(args[0], "--settings");
            let settings: serde_json::Value = serde_json::from_str(args[1]).unwrap();
            assert_eq!(settings["statusLine"], line);
            assert_eq!(settings["apiKeyHelper"].is_string(), helper);
            assert_eq!(settings["env"].is_object(), helper);
        }
    }

    #[test]
    fn isolated_environment_and_login_commands() {
        // Never mutate process-wide HOME in a parallel test or read a real Keychain item.
        if std::env::var_os("RUSTERM_AUTH_TEST_CHILD").is_none() {
            let dir = std::env::temp_dir().join(format!("rusterm-auth-env-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.alone()
                .env("HOME", &dir)
                .env("RUSTERM_AUTH_TEST_CHILD", "yes")
                .env("PATH", "/usr/bin:/bin");
            if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
                cmd.env("LLVM_PROFILE_FILE", profile);
            }
            let out = cmd
                .args([
                    "--exact",
                    "auth::tests::isolated_environment_and_login_commands",
                ])
                .output()
                .unwrap();
            fs::remove_dir_all(dir).unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stdout)
            );
            return;
        }
        let dir = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert!(dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("rusterm-auth-env-"));
        let bin = dir.join(".local/bin/claude");
        assert!(!bin.exists());
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(
            &bin,
            r#"#!/bin/sh
case "$*" in
"auth status --json") printf '{"loggedIn":true,"authMethod":"claude.ai"}';;
"auth logout") exit 0;;
"-p "*) printf '%s' "$CLAUDE_CONFIG_DIR";;
*) exit 3;;
esac"#,
        )
        .unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        let oauth = sample(AuthSource::OAuth);
        let api = sample(AuthSource::ApiKey);
        let login = oauth.login_options().unwrap();
        assert_eq!(login.args, ["auth", "login"]);
        assert_eq!(login.program, bin);
        assert!(login
            .env
            .iter()
            .any(|(k, v)| k == "CLAUDE_CONFIG_DIR" && Path::new(v) == oauth.config(&dir)));
        Job::Check.execute(&oauth).unwrap();
        Job::Logout.execute(&oauth).unwrap();
        let mut c = Command::new(&bin);
        api.configure(&mut c).unwrap();
        let args: Vec<_> = c.get_args().collect();
        assert_eq!(args[0], "--settings");
        assert!(args[1].to_str().unwrap().contains("apiKeyHelper"));
        an_api_key_profile_has_one_settings_argument(&api, &oauth);
        for mode in [Binding::default(), api, oauth.clone()] {
            let mut opts = SpawnOptions::new("/bin/rush", &dir)
                .env("RUSH_SHIM_DIR", "/old")
                .env("PATH", "/old:/usr/bin")
                .env("ANTHROPIC_API_KEY", "fixture");
            mode.prepare_shell(&mut opts).unwrap();
            if !mode.auth_source.native() {
                let shim = mode.config(&dir).with_file_name("bin");
                assert!(shim.join("claude").is_symlink());
                assert!(shim.join("rush-agent").is_symlink());
                assert!(!opts.env.iter().any(|(_, v)| v == "fixture"));
                assert!(opts
                    .env
                    .iter()
                    .any(|(k, v)| k == "RUSH_SHIM_DIR" && Path::new(v) == shim));
            }
        }
        fs::write(&bin, "#!/bin/sh\nexit 1\n").unwrap();
        assert!(Job::Check.execute(&oauth).is_err());
        assert!(Job::Logout.execute(&oauth).is_err());
    }
}
#[cfg(test)]
mod link_tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rusterm-link-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        dir
    }

    /// Two shells of one profile can start at the same time: each of them
    /// makes the same links.
    #[test]
    fn shells_that_start_together_all_get_the_link() {
        let dir = scratch("together");
        let exe = fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        for round in 0..200 {
            let bin = dir.join(round.to_string());
            fs::create_dir(&bin).unwrap();
            // Every second round starts with the link of an older Rusterm.
            if round % 2 == 1 {
                symlink("/old/rusterm", bin.join("claude")).unwrap();
            }
            let gate = std::sync::Barrier::new(8);
            std::thread::scope(|scope| {
                let started: Vec<_> = (0..8)
                    .map(|_| {
                        scope.spawn(|| {
                            gate.wait();
                            let link = link_cli(&bin, "claude")?;
                            // The link that this shell is about to use.
                            let found = fs::symlink_metadata(&link).map_err(|e| e.to_string())?;
                            Ok::<_, String>((link, found.ino()))
                        })
                    })
                    .collect();
                let seen: Vec<_> = started
                    .into_iter()
                    .map(|shell| {
                        shell.join().unwrap().unwrap_or_else(|e| {
                            panic!("round {round}: the shell did not start: {e}")
                        })
                    })
                    .collect();
                for (link, ino) in seen {
                    assert_eq!(fs::read_link(&link).unwrap(), exe);
                    // On macOS a link that is replaced while it is read can
                    // answer with `EINVAL`, so a right one must stay.
                    let last = fs::symlink_metadata(&link).unwrap().ino();
                    assert_eq!(ino, last, "round {round}: a right link was replaced");
                }
            });
            assert_eq!(fs::read_dir(&bin).unwrap().count(), 1, "left a temporary");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_in_the_place_of_a_link_is_kept_and_a_right_link_is_not_written_again() {
        let dir = scratch("kept");
        fs::write(dir.join("claude"), "a program of the user").unwrap();
        assert!(link_cli(&dir, "claude").is_err());
        assert_eq!(
            fs::read_to_string(dir.join("claude")).unwrap(),
            "a program of the user"
        );
        let link = link_cli(&dir, "rusterm").unwrap();
        let first = fs::symlink_metadata(&link).unwrap().ino();
        link_cli(&dir, "rusterm").unwrap();
        assert_eq!(fs::symlink_metadata(&link).unwrap().ino(), first);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    /// A job that runs in an older folder of the profile can be attached; no
    /// other folder is taken, and no other command keeps one.
    #[test]
    fn attach_keeps_a_known_folder_of_its_profile() {
        let binding = Binding {
            profile_id: "0123456789abcdef0123456789abcdef".to_owned(),
            auth_source: AuthSource::OAuth,
        };
        let home = Path::new("/h");
        let of = |name: &str, profile: &str| {
            OsString::from(format!("/h/.{name}/profiles/{profile}/claude"))
        };
        let folder = |args: &[&str], given: OsString| {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            attach_folder(&binding, &args, Some(given), home)
        };
        let attach = ["attach", "j1"];
        for name in [
            crate::names::CLI,
            crate::names::OLD.cli,
            crate::names::NEW.cli,
        ] {
            let given = of(name, &binding.profile_id);
            assert_eq!(folder(&attach, given.clone()), Some(given.into()), "{name}");
        }
        let other = "ffffffffffffffffffffffffffffffff";
        for given in [
            of(crate::names::OLD.cli, other),
            OsString::from("/h/.claude"),
            OsString::from("/elsewhere"),
            OsString::from(""),
        ] {
            assert_eq!(folder(&attach, given.clone()), None, "{given:?}");
        }
        let old = of(crate::names::OLD.cli, &binding.profile_id);
        assert_eq!(folder(&["--resume", "x"], old.clone()), None);
        assert_eq!(folder(&[], old), None);
    }
}
