use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn run(home: &Path, args: &[&str], success: bool) -> Output {
    let out = Command::new(env!("CARGO_BIN_EXE_rsplug"))
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("RSPLUG_CONFIG_FILES")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .args(args)
        .arg("plugins.toml")
        .output()
        .unwrap();
    assert_eq!(
        out.status.success(),
        success,
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn repo(home: &Path, name: &str, value: &str) -> String {
    let root = home.join(name);
    fs::create_dir_all(root.join("plugin")).unwrap();
    fs::write(
        root.join("plugin").join(format!("{name}.lua")),
        format!("vim.g.{name} = '{value}'\n"),
    )
    .unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            value,
        ],
    ] {
        assert!(
            Command::new("git")
                .current_dir(&root)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    {
        let path = root.to_string_lossy().replace('\\', "/");
        format!("file:///{}", path.trim_start_matches('/'))
    }
}

fn locked(home: &Path) -> serde_json::Value {
    let bytes = fs::read(home.join(".cache/rsplug/rsplug.lock.json")).unwrap();
    serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["locked"].clone()
}

fn nvim(home: &Path, script: &str) {
    if Command::new("nvim").arg("--version").output().is_err() {
        eprintln!("nvim unavailable, skipping editor assertions");
        return;
    }
    let file = home.join("verify.lua");
    fs::write(
        &file,
        format!(
            r#"
local ok, why = pcall(function()
    {script}
end)
if not ok then print(why); vim.cmd("cquit 1") end
vim.cmd("qa!")
"#
        ),
    )
    .unwrap();
    let out = Command::new("nvim")
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("NVIM_APPNAME", "rsplug-selection-test")
        .args([
            "--headless",
            "-i",
            "NONE",
            "-u",
            ".cache/rsplug/init.lua",
            "-c",
            "luafile verify.lua",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn selected_update_preserves_the_live_pack_even_if_the_other_spec_disappears() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let first = repo(home, "first", "old");
    let second = repo(home, "second", "unchanged");
    let config = home.join("plugins.toml");
    let spec = format!("[[plugins]]\nrepo={first:?}\nstart=true\n");
    fs::write(&config, format!("{spec}[[plugins]]\nrepo={second:?}\nname='renamed'\nstart=true\n[[plugins]]\nrepo='file:///rsplug-does-not-exist'\n")).unwrap();
    run(home, &["-i", "-p", "first", "-p", "renamed"], true);
    let before = locked(home);
    assert_eq!(before.as_object().unwrap().len(), 2);
    fs::rename(home.join("second"), home.join("offline")).unwrap();
    repo(home, "first", "new");
    fs::write(&config, spec).unwrap();
    run(home, &["-u", "-p", &first], true);
    let after = locked(home);
    assert_ne!(before[&first[7..]], after[&first[7..]]);
    assert_eq!(before[&second[7..]], after[&second[7..]]);
    nvim(
        home,
        "assert(vim.g.first == 'new' and vim.g.second == 'unchanged')",
    );
    run(home, &["-i", "--locked", "-p", "first"], true);
    assert_eq!(locked(home), after);
    run(home, &["-u", "-p", "unknown"], false);
    run(home, &["-p", "first"], false);
    run(home, &["--locked", "-u", "-p", "first"], false);
    assert_eq!(locked(home), after);
}

#[test]
fn overrides_bypass_acquisition_but_use_the_real_lazy_loader() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let dep = repo(home, "dep", "dependency");
    let remote = repo(home, "upstream", "remote");
    let local = home.join("checkout");
    fs::create_dir_all(local.join("plugin")).unwrap();
    let source = local.join("plugin/dev.lua");
    fs::write(&source, "vim.g.loaded_dev = 'one'\nvim.api.nvim_create_user_command('DevTest', function() vim.g.called = true end, {})").unwrap();
    fs::write(home.join("dev.toml"), "[local]\nexample='checkout'\n").unwrap();
    fs::write(
        home.join("plugins.toml"),
        format!(
            r#"
[[plugins]]
repo={dep:?}
[[plugins]]
name='example'
repo={remote:?}
depends='dep'
on_cmd='DevTest'
on_event='User TestDev'
on_ft='testdev'
lua_before="vim.g.hook = 'before'"
lua_after="vim.g.hook = vim.g.hook .. '-after'"
"#
        ),
    )
    .unwrap();
    fs::rename(home.join("upstream"), home.join("offline")).unwrap();
    let overlay = ["-i", "-p", "example", "--overrides", "dev.toml"];
    let out = run(home, &overlay, true);
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        log.contains("INFO") && log.contains("example") && log.contains("dev.toml"),
        "{log}"
    );
    let lock = locked(home);
    assert_eq!(lock.as_object().unwrap().len(), 1);
    assert!(lock.get(&dep[7..]).is_some());
    nvim(
        home,
        "assert(not vim.g.loaded_dev); vim.cmd('DevTest'); assert(vim.g.called and vim.g.loaded_dev == 'one' and vim.g.hook == 'before-after' and vim.g.dep == 'dependency')",
    );
    fs::write(&source, "vim.g.loaded_dev = 'two'").unwrap();
    nvim(
        home,
        "vim.cmd('doautocmd User TestDev'); assert(vim.g.loaded_dev == 'one')",
    );
    run(
        home,
        &["-u", "-p", "example", "--overrides", "dev.toml"],
        true,
    );
    nvim(
        home,
        "vim.cmd('setfiletype testdev'); assert(vim.g.loaded_dev == 'two')",
    );
    assert_eq!(lock, locked(home));
    assert!(!local.join(".rsplug-manifest-v1.json").exists());
    fs::rename(home.join("offline"), home.join("upstream")).unwrap();
    run(home, &["-i", "-p", "example"], true);
    assert_eq!(locked(home).as_object().unwrap().len(), 2);
    nvim(
        home,
        "vim.cmd('doautocmd User TestDev'); assert(not vim.g.loaded_dev and vim.g.upstream == 'remote')",
    );
}

#[test]
fn replacing_a_selected_checkout_does_not_require_the_old_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let first = repo(home, "first", "old");
    let second = repo(home, "second", "retained");
    fs::write(
        home.join("plugins.toml"),
        format!(
            "[[plugins]]\nrepo={first:?}\nstart=true\n[[plugins]]\nrepo={second:?}\nstart=true\n"
        ),
    )
    .unwrap();
    run(home, &["-i"], true);
    let root = home.join(".cache/rsplug");
    let active = fs::canonicalize(root.join("init.lua")).unwrap();
    let inputs = fs::read(active.with_file_name("inputs.json")).unwrap();
    let inputs: Vec<serde_json::Value> = serde_json::from_slice(&inputs).unwrap();
    let old_path = |name: &str| {
        let input = inputs.iter().find(|input| input["name"] == name).unwrap();
        root.join("repos")
            .join(input["snapshot"]["root"].as_str().unwrap())
    };
    fs::rename(old_path("first"), home.join("lost-first")).unwrap();
    repo(home, "first", "replacement");
    run(home, &["-i", "-u", "-p", "first"], true);
    nvim(
        home,
        "assert(vim.g.first == 'replacement' and vim.g.second == 'retained')",
    );
    fs::rename(old_path("second"), home.join("lost-second")).unwrap();
    let outcome = run(home, &["-i", "-u", "-p", "first"], false);
    assert!(String::from_utf8_lossy(&outcome.stderr).contains("cannot reuse snapshot"));
}

#[test]
fn an_unselected_alias_protects_the_shared_lock_even_when_absent_from_the_config() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let remote = repo(home, "upstream", "v1");
    let one = format!("[[plugins]]\nname='one'\nrepo={remote:?}\nstart=true\n");
    let two = format!("[[plugins]]\nname='two'\nrepo={remote:?}\nstart=true\n");
    let config = home.join("plugins.toml");
    fs::write(&config, format!("{one}{two}")).unwrap();
    run(home, &["-i", "-p", "one"], true);
    run(home, &["-i"], true);
    let before = locked(home);
    let init = home.join(".cache/rsplug/init.lua");
    let active = fs::read_link(&init).unwrap();
    fs::rename(home.join("upstream"), home.join("offline")).unwrap();
    for spec in [format!("{one}{two}"), one.clone()] {
        fs::write(&config, spec).unwrap();
        for flag in ["-i", "-u"] {
            let outcome = run(home, &[flag, "-p", "one"], false);
            let error = String::from_utf8_lossy(&outcome.stderr);
            assert!(
                error.contains("shares a lock entry with unselected plugin two"),
                "{error}"
            );
            assert_eq!(locked(home), before);
            assert_eq!(fs::read_link(&init).unwrap(), active);
        }
    }
    fs::rename(home.join("offline"), home.join("upstream")).unwrap();
    repo(home, "upstream", "v2");
    fs::write(config, format!("{one}{two}")).unwrap();
    run(home, &["-u", "-p", "one", "-p", "two"], true);
    assert_ne!(locked(home), before);
}

#[test]
fn failed_overlays_and_interrupted_staging_leave_no_unowned_snapshots() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let source = home.join("checkout/plugin");
    fs::create_dir_all(&source).unwrap();
    let config = home.join("plugins.toml");
    let overlay = home.join("dev.toml");
    let spec = "[[plugins]]\nname='demo'\nrepo='file:///not-fetched'\nstart=true\n";
    let file = source.join("dev.lua");
    fs::write(&config, spec).unwrap();
    fs::write(&overlay, "[local]\ndemo='checkout'\n").unwrap();
    fs::write(&file, "return 0").unwrap();
    let args = ["-i", "--overrides", "dev.toml"];
    run(home, &args, true);
    let root = home.join(".cache/rsplug");
    let store = root.join("repos/.local");
    let before = fs::read_link(root.join("init.lua")).unwrap();
    let snapshot = fs::read_dir(&store)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(
        &config,
        format!("{spec}[[plugins]]\nname='missing'\nrepo='file:///not-fetched-either'\n"),
    )
    .unwrap();
    fs::write(&overlay, "[local]\ndemo='checkout'\nmissing='not-there'\n").unwrap();
    for n in 1..=3 {
        fs::write(&file, format!("return {n}")).unwrap();
        run(home, &args, false);
        assert_eq!(fs::read_dir(&store).unwrap().count(), 1);
        assert!(snapshot.is_dir());
        assert_eq!(fs::read_link(root.join("init.lua")).unwrap(), before);
    }
    fs::create_dir(store.join(".capture-Zz0123")).unwrap();
    fs::create_dir(store.join("f".repeat(32))).unwrap();
    fs::write(config, spec).unwrap();
    fs::write(overlay, "[local]\ndemo='checkout'\n").unwrap();
    fs::write(file, "return 0").unwrap();
    run(home, &args, true);
    assert_eq!(fs::read_dir(&store).unwrap().count(), 1);
    assert!(snapshot.is_dir());
    assert_eq!(fs::read_link(root.join("init.lua")).unwrap(), before);
}

#[test]
fn cold_aliases_share_only_complete_worktrees() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let remote = repo(home, "upstream", "one");
    let declarations = (1..=4)
        .map(|n| format!("[[plugins]]\nname='alias{n}'\nrepo={remote:?}\nstart=true\n"))
        .collect::<String>();
    fs::write(home.join("plugins.toml"), declarations).unwrap();
    run(home, &["-i"], true);
    let root = home.join(".cache/rsplug");
    let entry = fs::read_link(root.join("init.lua")).unwrap();
    let frozen = fs::read(root.join(entry).with_file_name("inputs.json")).unwrap();
    let inputs: Vec<serde_json::Value> = serde_json::from_slice(&frozen).unwrap();
    assert_eq!(inputs.len(), 4);
    let snapshot = &inputs[0]["snapshot"];
    assert!(snapshot.is_object());
    assert!(inputs.iter().all(|input| input["snapshot"] == *snapshot));
    nvim(home, "assert(vim.g.upstream == 'one')");
}
