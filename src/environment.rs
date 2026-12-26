//! Environment variables that the daemon and language servers get.
//!
//! Both outlive the call that starts them, and language servers run code of the project, such as
//! build scripts. They therefore only get variables that are known to be needed and to hold no
//! secrets, instead of all but those that look like one.

use std::env;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::daemon::registry::load_user_config;

/// Variables that are passed on. Upper and lower case are the same.
const PASSED_NAMES: &[&str] = &[
    // System and user
    "PATH",
    "PATHEXT",
    "HOME",
    "USER",
    "USERNAME",
    "USERDOMAIN",
    "USERPROFILE",
    "LOGNAME",
    "HOMEDRIVE",
    "HOMEPATH",
    "SHELL",
    "TERM",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "ALLUSERSPROFILE",
    "PUBLIC",
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    "WINDIR",
    "COMSPEC",
    "COMPUTERNAME",
    "OS",
    "NUMBER_OF_PROCESSORS",
    "TEMP",
    "TMP",
    "TMPDIR",
    "TZ",
    "LANG",
    // Network access of package managers
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CURL_CA_BUNDLE",
    "REQUESTS_CA_BUNDLE",
    // C toolchains, for build scripts and cgo
    "CC",
    "CXX",
    "CPP",
    "AR",
    "AS",
    "LD",
    "NM",
    "RANLIB",
    "CFLAGS",
    "CXXFLAGS",
    "CPPFLAGS",
    "LDFLAGS",
    "CPATH",
    "C_INCLUDE_PATH",
    "CPLUS_INCLUDE_PATH",
    "LIBRARY_PATH",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    "SDKROOT",
    "DEVELOPER_DIR",
    "MACOSX_DEPLOYMENT_TARGET",
    "INCLUDE",
    "LIB",
    "LIBPATH",
    "VCINSTALLDIR",
    "VCTOOLSINSTALLDIR",
    "VCTOOLSVERSION",
    "VSINSTALLDIR",
    "VISUALSTUDIOVERSION",
    "UCRTVERSION",
    "UNIVERSALCRTSDKDIR",
    "LIBCLANG_PATH",
    "CMAKE",
    "CMAKE_GENERATOR",
    "CMAKE_PREFIX_PATH",
    "PROTOC",
    "PROTOC_INCLUDE",
    // Go
    "GOPATH",
    "GOROOT",
    "GOBIN",
    "GOCACHE",
    "GOMODCACHE",
    "GOTMPDIR",
    "GOENV",
    "GOFLAGS",
    "GOPROXY",
    "GONOPROXY",
    "GOPRIVATE",
    "GOSUMDB",
    "GONOSUMDB",
    "GOINSECURE",
    "GOTOOLCHAIN",
    "GOWORK",
    "GOOS",
    "GOARCH",
    "GOARM",
    "GOARM64",
    "GOAMD64",
    "GOEXPERIMENT",
    "GO111MODULE",
    // Node.js, without NODE_OPTIONS, which can load code
    "NODE_PATH",
    "NODE_EXTRA_CA_CERTS",
    // Python, without PYTHONSTARTUP and others that name code to run
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
    "CONDA_DEFAULT_ENV",
    "CONDA_SHLVL",
    "PYTHONPATH",
    "PYTHONHOME",
    "PYTHONUSERBASE",
    "PYTHONNOUSERSITE",
    "PYTHONSAFEPATH",
    "PYTHONUTF8",
    "PYTHONIOENCODING",
    "PYTHONDONTWRITEBYTECODE",
    "PYTHONUNBUFFERED",
    "PYTHONHASHSEED",
];

/// Beginnings of further names that are passed on.
const PASSED_PREFIXES: &[&str] = &[
    "FASTLSP_",
    "LC_",
    "XDG_",
    "PROCESSOR_",
    "PROGRAMFILES",
    "PROGRAMW6432",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMW6432",
    "RUST",
    "CARGO_",
    "CC_",
    "CXX_",
    "AR_",
    "CFLAGS_",
    "CXXFLAGS_",
    "PKG_CONFIG",
    "WINDOWSSDK",
    "LLVM_",
    "BINDGEN_",
    "OPENSSL_",
    "CGO_",
    "NVM_",
    "VOLTA_",
    "FNM_",
    "PNPM_",
    "ASDF_",
    "MISE_",
    "PYENV_",
    "UV_",
    "NIX_",
];

/// Parts of names that hold secrets, whatever the lists above say. An example is
/// `CARGO_REGISTRY_TOKEN`.
const SECRET_PARTS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSW",
    "PASSPHRASE",
    "CREDENTIAL",
    "KEY",
    "AUTH",
    "SSH",
];

/// Directories that programs load code from. Unlike in other variables, a relative path cannot be
/// anything else, and depends on the current directory.
const CODE_PATHS: &[&str] = &[
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
    "PYTHONHOME",
    "PYTHONUSERBASE",
    "PYTHONPATH",
    "NODE_PATH",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
];

/// Directories of the user and the system. Programs need them even if a home directory is a
/// workspace itself. `PATH` is up to the caller.
const NEVER_FILTERED: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "ALLUSERSPROFILE",
    "PUBLIC",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "TEMP",
    "TMP",
    "TMPDIR",
];

/// Keeps Windows programs from running files in the current directory, which is the project, when
/// they look for a command.
#[cfg(windows)]
const NO_CURRENT_DIRECTORY: &str = "NoDefaultCurrentDirectoryInExePath";

/// Returns the environment for a daemon started by this process.
pub fn for_daemon() -> Vec<(OsString, OsString)> {
    // The daemon reports what is wrong with the configuration when it needs it.
    let config = load_user_config().unwrap_or_default();
    for_child(&config.pass_env, Path::is_absolute)
}

/// Returns the variables of this process that are safe to pass on, and those named by `pass_env`.
/// Paths and lists of paths only keep what `is_trusted` accepts.
pub fn for_child(
    pass_env: &[String],
    is_trusted: impl Fn(&Path) -> bool,
) -> Vec<(OsString, OsString)> {
    #[cfg_attr(not(windows), allow(unused_mut, reason = "only Windows adds one"))]
    let mut vars = select(env::vars_os(), pass_env, is_trusted);
    #[cfg(windows)]
    {
        vars.retain(|(name, _)| !name.eq_ignore_ascii_case(NO_CURRENT_DIRECTORY));
        vars.push((NO_CURRENT_DIRECTORY.into(), "1".into()));
    }
    vars
}

fn select(
    vars: impl Iterator<Item = (OsString, OsString)>,
    pass_env: &[String],
    is_trusted: impl Fn(&Path) -> bool,
) -> Vec<(OsString, OsString)> {
    vars.filter_map(|(name, value)| {
        let upper = name.to_str()?.to_ascii_uppercase();
        if pass_env
            .iter()
            .any(|pass| pass.eq_ignore_ascii_case(&upper))
        {
            return Some((name, value));
        }
        if !is_passed(&upper) || has_credentials(&upper, &value) {
            return None;
        }
        if NEVER_FILTERED.contains(&upper.as_str()) {
            return Some((name, value));
        }
        let is_code = CODE_PATHS.contains(&upper.as_str());
        let is_kept = |path: &PathBuf| {
            if path.is_absolute() {
                is_trusted(path)
            } else {
                !is_code
            }
        };
        // Splitting takes other values apart, such as URLs.
        if env::split_paths(&value).all(|path| is_kept(&path)) {
            return Some((name, value));
        }
        let kept = env::join_paths(env::split_paths(&value).filter(is_kept)).ok()?;
        (!kept.is_empty()).then_some((name, kept))
    })
    .collect()
}

fn is_passed(upper: &str) -> bool {
    (PASSED_NAMES.contains(&upper) || PASSED_PREFIXES.iter().any(|start| upper.starts_with(start)))
        && !SECRET_PARTS.iter().any(|part| upper.contains(part))
}

/// Returns true for URLs with a user name, which come with a password or are one themselves.
fn has_credentials(upper: &str, value: &OsStr) -> bool {
    let value = value.to_string_lossy();
    // Proxies may be written without `http://`.
    if upper.ends_with("_PROXY") {
        return value.contains('@');
    }
    value.split("://").skip(1).any(|rest| {
        rest.split(['/', '?', '#', ' ', ',', ';', '|'])
            .next()
            .is_some_and(|host| host.contains('@'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selected(vars: &[(&str, &str)], pass_env: &[&str]) -> Vec<String> {
        let vars = vars.iter().map(|(name, value)| (name.into(), value.into()));
        let pass_env: Vec<String> = pass_env.iter().map(ToString::to_string).collect();
        let mut kept: Vec<String> = select(vars, &pass_env, Path::is_absolute)
            .into_iter()
            .map(|(name, _)| name.into_string().unwrap())
            .collect();
        kept.sort();
        kept
    }

    #[test]
    fn only_known_variables_without_secrets_are_passed_on() {
        let kept = [
            ("CARGO_HOME", "/home/u/.cargo"),
            ("GOPROXY", "https://proxy.golang.org,direct"),
            ("HTTPS_PROXY", "http://proxy:3128"),
            ("Path", "/usr/bin"),
            ("RUSTFLAGS", "--cfg tokio_unstable"),
        ];
        let dropped = [
            ("ANYTHING", "x"),
            ("AWS_SECRET_ACCESS_KEY", "x"),
            ("CARGO_REGISTRIES_COMPANY_TOKEN", "x"),
            ("GITHUB_TOKEN", "x"),
            ("NODE_OPTIONS", "--require ./x.js"),
            ("SSH_AUTH_SOCK", "/tmp/agent"),
            ("UV_PUBLISH_PASSWORD", "x"),
            // Would be fine without the credentials.
            ("ALL_PROXY", "user:password@proxy:3128"),
            ("GOFLAGS", "-x=https://token@example.com/"),
            ("UV_INDEX_URL", "https://u:p@example.com/simple"),
        ];
        let all: Vec<_> = kept.iter().chain(&dropped).copied().collect();
        assert_eq!(selected(&all, &[]), kept.map(|(name, _)| name));
        assert_eq!(
            selected(&dropped, &["github_token", "ANYTHING", "MISSING"]),
            ["ANYTHING", "GITHUB_TOKEN"]
        );
    }

    #[test]
    fn code_is_only_loaded_from_trusted_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let [ours, theirs] = ["ours", "theirs"].map(|name| tmp.path().join(name));
        let relative = Path::new("lib").to_path_buf();
        let list = env::join_paths([&relative, &ours, &theirs]).unwrap();
        let of = |name: &str, value: &OsStr| {
            let vars = std::iter::once((name.into(), value.to_os_string()));
            select(vars, &[], |dir| dir != theirs)
        };
        for name in CODE_PATHS {
            assert_eq!(of(name, &list), [(name.into(), ours.clone().into())]);
            assert!(of(name, theirs.as_os_str()).is_empty());
        }
        // Relative values of other variables may not be paths at all.
        let kept = env::join_paths([&relative, &ours]).unwrap();
        assert_eq!(of("GOPATH", &list), [("GOPATH".into(), kept)]);
        assert!(of("GOPATH", theirs.as_os_str()).is_empty());
    }

    #[test]
    fn single_directories_and_programs_have_to_be_trusted_too() {
        let tmp = tempfile::tempdir().unwrap();
        let [ours, theirs] = ["ours", "theirs"].map(|name| tmp.path().join(name));
        for name in [
            "VIRTUAL_ENV",
            "CONDA_PREFIX",
            "PYTHONHOME",
            "PYTHONUSERBASE",
            "GOROOT",
            "RUSTC_WRAPPER",
        ] {
            for (value, kept) in [(&ours, true), (&theirs, false)] {
                let vars = std::iter::once((name.into(), value.clone().into_os_string()));
                let selected = select(vars, &[], |dir| dir != theirs);
                assert_eq!(!selected.is_empty(), kept, "{name}={value:?}");
            }
        }
        // These run code or load it, and no server needs them.
        let unknown = ["PYTHONSTARTUP", "PYTHONPYCACHEPREFIX", "PYTHONBREAKPOINT"];
        assert!(selected(&unknown.map(|name| (name, "x")), &[]).is_empty());
        // Other values stay as they are.
        let proxy = "https://proxy.golang.org,direct";
        let vars = std::iter::once(("GOPROXY".into(), proxy.into()));
        let kept = select(vars, &[], |dir| dir != theirs);
        assert_eq!(kept, [("GOPROXY".into(), proxy.into())]);
    }

    #[cfg(windows)]
    #[test]
    fn programs_are_not_searched_in_the_current_directory() {
        let vars = for_child(&[], |_| true);
        let set = vars.iter().filter(|(name, _)| name == NO_CURRENT_DIRECTORY);
        assert_eq!(set.map(|(_, value)| value).collect::<Vec<_>>(), ["1"]);
    }
}
