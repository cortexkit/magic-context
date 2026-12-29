use super::*;

fn setup(user: &Value) -> Home {
    let mut home = home(user);
    let config = home._root.path().join("cortexkit");
    fs::rename(home.user.parent().unwrap(), &config).unwrap();
    home.user = config.join(home.user.file_name().unwrap());
    home
}

impl Home {
    fn own_file(&self) -> PathBuf {
        self.user.with_file_name("magic-context.module.jsonc")
    }

    fn start(&self) -> Loader {
        struct Env(PathBuf);
        impl cortexkit_paths::EnvSource for Env {
            fn var_os(&self, key: &str) -> Option<std::ffi::OsString> {
                matches!(key, "XDG_CONFIG_HOME" | "APPDATA")
                    .then(|| self.0.clone().into_os_string())
            }
        }
        Loader::from_env(&Env(self._root.path().into()))
            .unwrap()
            .start_managed(&self.data)
    }

    fn plugin_file(&self) -> &'static str {
        let plugin = r#"{"dreamer":{"disable":true},"memory":{"enabled":false}}"#;
        fs::write(&self.user, plugin).unwrap();
        fs::write(
            self.data.join(crate::storage_paths::PREVIOUS_CONTEXT_DB),
            "",
        )
        .unwrap();
        plugin
    }
}

#[test]
fn own_file_is_declared_and_converted_beside_the_old_store_and_plugin_file() {
    let home = setup(&json!({}));
    let plugin = home.plugin_file();
    let original = r#"{"dreamer":{"disable":false},"execute_threshold_percentage":79}"#;
    let own = home.own_file();
    fs::write(&own, original).unwrap();

    let loader = home.start();
    let declaration = loader.config_declaration().unwrap();
    assert_eq!(declaration.user_file, own.to_str().unwrap());
    assert!(loader.project_settings_available());
    let rewritten = read(&own);
    assert_ne!(rewritten, original);
    let mut backups = fs::read_dir(home.data.join(BACKUP_FOLDER)).unwrap();
    assert_eq!(read(&backups.next().unwrap().unwrap().path()), original);
    assert!(backups.next().is_none());
    loader
        .config_apply(&view(serde_json::from_str(&rewritten).unwrap(), 1))
        .unwrap();
    assert_eq!(threshold(&loader), 79.0);
    assert!(loader.resolve(None, OPUS, 200_000).memory_enabled);
    loader.config_files();
    assert_eq!(threshold(&loader), 79.0);
    assert!(loader.resolve(None, OPUS, 200_000).memory_enabled);
    assert_eq!(read(&home.user), plugin);
}

#[test]
fn creating_and_removing_the_own_file_does_not_reselect_until_restart() {
    let home = setup(&file_at_80());
    let legacy = home.start();
    fs::write(
        home.own_file(),
        r#"{"execute_threshold_percentage":{"default":72}}"#,
    )
    .unwrap();
    legacy.config_files();
    assert_eq!(
        legacy.config_declaration().unwrap().user_file,
        home.user.to_str().unwrap()
    );
    assert_eq!(threshold(&legacy), 80.0);

    let separate = home.start();
    separate.config_files();
    assert_eq!(threshold(&separate), 72.0);
    fs::remove_file(home.own_file()).unwrap();
    assert_eq!(
        separate.config_declaration().unwrap().user_file,
        home.own_file().to_str().unwrap()
    );
    assert_eq!(threshold(&separate), 65.0);
    let restarted = home.start();
    restarted.config_files();
    assert_eq!(threshold(&restarted), 80.0);
}

#[cfg(unix)]
#[test]
fn own_file_link_to_empty_document_counts_without_replacing_the_link() {
    let home = setup(&json!({}));
    home.plugin_file();
    let target = home.data.join("dotfiles.jsonc");
    fs::write(&target, "{}\n").unwrap();
    let own = home.own_file();
    std::os::unix::fs::symlink(&target, &own).unwrap();
    let loader = home.start();
    assert_eq!(
        loader.config_declaration().unwrap().user_file,
        own.to_str().unwrap()
    );
    loader.config_apply(&view(json!({}), 1)).unwrap();
    assert_eq!(threshold(&loader), 65.0);
    assert!(loader.resolve(None, OPUS, 200_000).memory_enabled);
    assert_eq!(read(&target), "{}\n");
    assert_eq!(fs::read_link(&own).unwrap(), target);
}

#[test]
fn own_file_refused_by_an_old_core_keeps_approved_settings_or_defaults() {
    for (saved, expected) in [(false, 65.0), (true, 76.0)] {
        let home = setup(&json!({}));
        let plugin = home.plugin_file();
        if saved {
            Loader::with_user_path(home.user.clone())
                .managed(&home.data)
                .config_apply(&view(
                    json!({"execute_threshold_percentage":{"default":76}}),
                    1,
                ))
                .unwrap();
        }
        let own = home.own_file();
        fs::write(&own, file_at_80().to_string()).unwrap();
        let logs = crate::test_log::capture();
        let loader = home.start();
        for _ in 0..2 {
            loader.on_config_error(&refused("path_invalid"));
        }
        // No approval can follow this refusal, so nothing may go on waiting.
        assert!(!matches!(
            *loader.managed.as_ref().unwrap().lock(),
            State::Waiting { .. }
        ));
        assert_eq!(logs.count("needs CortexKit core 0.25.66"), 1);
        assert!(logs.text().contains(own.to_str().unwrap()));
        assert_eq!(
            loader.config_declaration().unwrap().user_file,
            own.to_str().unwrap()
        );
        let settings = loader.resolve(None, OPUS, 200_000);
        assert_eq!(settings.execute_threshold_percentage, expected);
        assert!(settings.memory_enabled);
        assert!(loader.project_settings_available());
        assert_eq!(read(&home.user), plugin);
    }
}

#[test]
fn invalid_blank_own_file_stays_untouched_and_never_uses_the_plugin_file() {
    for blank in ["", "// Add settings here\n"] {
        let home = setup(&json!({}));
        let plugin = home.plugin_file();
        let own = home.own_file();
        fs::write(&own, blank).unwrap();
        let loader = home.start();
        assert_eq!(
            loader.config_declaration().unwrap().user_file,
            own.to_str().unwrap()
        );
        loader.on_config_state(&refusal(ConfigAvailability::NoApprovedConfig));
        assert_eq!(threshold(&loader), 65.0);
        assert!(loader.resolve(None, OPUS, 200_000).memory_enabled);
        assert_eq!(read(&own), blank);
        assert_eq!(read(&home.user), plugin);
        assert!(!home.data.join(BACKUP_FOLDER).exists());
    }
}
