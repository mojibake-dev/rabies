//! rabies: settings go by `RABIES_*` names. In the environment and in the config file a
//! `RABIES_X` setting is the same as goose's `GOOSE_X`, and wins when both are set; the
//! config file is written with `RABIES_*` names. Inside the code the settings keep goose's
//! names, so upstream code reads them unchanged and merges stay small.

use std::env::VarError;
use std::ffi::OsString;

/// The name users see for a goose setting: `RABIES_X` for `GOOSE_X`.
pub fn rabies_name(key: &str) -> Option<String> {
    key.strip_prefix("GOOSE_")
        .map(|rest| format!("RABIES_{rest}"))
}

/// The name the code uses for a setting written as `RABIES_X`.
pub(crate) fn goose_name(key: &str) -> Option<String> {
    key.strip_prefix("RABIES_")
        .map(|rest| format!("GOOSE_{rest}"))
}

/// `std::env::var`, reading `RABIES_X` first when `key` is `GOOSE_X`.
pub fn env_var(key: &str) -> Result<String, VarError> {
    if let Some(name) = rabies_name(key) {
        match std::env::var(name) {
            Err(VarError::NotPresent) => {}
            found => return found,
        }
    }
    std::env::var(key)
}

/// `std::env::var_os`, reading `RABIES_X` first when `key` is `GOOSE_X`.
pub fn env_var_os(key: &str) -> Option<OsString> {
    rabies_name(key)
        .and_then(std::env::var_os)
        .or_else(|| std::env::var_os(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rabies_names_win_and_goose_names_still_work() {
        let _env = env_lock::lock_env([
            ("RABIES_NAMES_TEST_A", Some("rabies")),
            ("GOOSE_NAMES_TEST_A", Some("goose")),
            ("RABIES_NAMES_TEST_B", None),
            ("GOOSE_NAMES_TEST_B", Some("goose")),
        ]);
        assert_eq!(env_var("GOOSE_NAMES_TEST_A").unwrap(), "rabies");
        assert_eq!(env_var("GOOSE_NAMES_TEST_B").unwrap(), "goose");
        assert_eq!(env_var_os("GOOSE_NAMES_TEST_A").unwrap(), "rabies");
        assert!(env_var("GOOSE_NAMES_TEST_C").is_err());
        assert_eq!(rabies_name("GOOSE_MODE").as_deref(), Some("RABIES_MODE"));
        assert_eq!(goose_name("RABIES_MODE").as_deref(), Some("GOOSE_MODE"));
        assert_eq!(rabies_name("OPENROUTER_API_KEY"), None);
    }

    #[test]
    fn the_config_file_holds_rabies_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(
            &path,
            "RABIES_MODEL: glm\nGOOSE_PROVIDER: old\nRABIES_PROVIDER: new\n",
        )
        .unwrap();
        let config =
            crate::config::Config::new_with_file_secrets(&path, dir.path().join("secrets.yaml"))
                .unwrap();
        assert_eq!(config.get_param::<String>("GOOSE_MODEL").unwrap(), "glm");
        assert_eq!(config.get_param::<String>("GOOSE_PROVIDER").unwrap(), "new");

        config.set_param("GOOSE_MODE", "plan").unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("RABIES_MODE: plan"), "{written}");
        assert!(
            !written.lines().any(|line| line.starts_with("GOOSE_")),
            "{written}"
        );
        assert_eq!(config.get_param::<String>("GOOSE_MODE").unwrap(), "plan");
    }
}
