#![cfg(feature = "cli")]

use ectool::{rehash_entry, serialize_binpkg, BinpkgEntry, BinpkgResult};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn entry(name: &str, class: &str, address: u32) -> BinpkgEntry {
    let mut entry = BinpkgEntry {
        name: name.into(),
        image_type: class.into(),
        addr: address,
        flash_size: 4,
        offset: 0,
        image_size: 4,
        hash: String::new(),
        vt: 0,
        vtsize: 0,
        rsvd: 0,
        pdata: 0,
        data: Some(vec![1, 2, 3, 4]),
    };
    rehash_entry(&mut entry);
    entry
}

fn package(path: &Path, entries: Vec<BinpkgEntry>) {
    let mut header = vec![0; 52];
    header[..8].copy_from_slice(b"111\0\0\0\0\0");
    header[8..12].copy_from_slice(b"bpkg");
    header[20..28].copy_from_slice(b"SHA256\0\0");
    fs::write(
        path,
        serialize_binpkg(&BinpkgResult {
            product_name: "unknown".into(),
            raw_header: header,
            entries,
        }),
    )
    .unwrap();
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ectool"))
        .args(args)
        .output()
        .unwrap()
}
fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}
fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}
fn flash(file: &Path, agent: &Path, flags: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ectool"));
    command
        .arg("flash")
        .arg(file)
        .arg("--agentboot")
        .arg(agent)
        .args(flags)
        .output()
        .unwrap()
}

#[test]
fn inspect_uses_content_and_lists_metadata_and_stable_indices() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("firmware.anything");
    package(
        &path,
        vec![
            entry("configuration.json", "XPKGDCMN", 0),
            entry("app", "AP", 0x880000),
            entry("updater", "PKGFLX", 0xa58000),
        ],
    );
    let output = run(&["inspect", path.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    let table: Vec<&str> = text.lines().skip(1).take(4).collect();
    assert_eq!(
        table,
        [
            "INDEX  NAME                CLASS     STATUS     STORAGE   PACKAGE_ADDRESS  RESOLVED_TARGET  SIZE  DECLARED_ALLOCATION",
            "0      configuration.json  XPKGDCMN  metadata   -         0x00000000       -                4     4",
            "1      app                 AP        flashable  ap-flash  0x00880000       0x00880000       4     4",
            "2      updater             PKGFLX    flashable  ap-flash  0x00A58000       0x00A58000       4     4",
        ]
    );
    assert!(text.contains("UNKNOWN"));
}

#[test]
fn default_and_class_plans_include_pkgflx_and_keep_package_order() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("firmware");
    let agent = temp.path().join("missing-agent");
    package(
        &path,
        vec![
            entry("config.ini", "CFG", 0),
            entry("updater", "PKGFLX", 0xa58000),
            entry("app", "AP", 0x880000),
        ],
    );
    for flags in [vec![], vec!["--class", "ap,pkgflx", "--class", "ap"]] {
        let output = flash(&path, &agent, &flags);
        assert!(stderr(&output).contains("Failed to read agentboot"));
        let text = stdout(&output);
        assert!(text.find("[1] updater").unwrap() < text.find("[2] app").unwrap());
        assert!(!text.contains("config.ini"));
        assert!(text.contains("target 0x00A58000"));
        assert!(text.contains("target 0x00880000"));
    }
}

#[test]
fn ambiguous_names_error_and_explicit_index_disambiguates_before_device_io() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("firmware");
    let agent = temp.path().join("missing-agent");
    package(
        &path,
        vec![
            entry("duplicate", "AP", 0x880000),
            entry("duplicate", "PKGFLX", 0xa58000),
        ],
    );
    let named = flash(&path, &agent, &["--entry", "duplicate"]);
    assert!(stderr(&named).contains("duplicate package name"));
    assert!(!stderr(&named).contains("Failed to read agentboot"));
    let indexed = flash(&path, &agent, &["--entry-index", "1"]);
    assert!(stderr(&indexed).contains("Failed to read agentboot"));
    assert!(stdout(&indexed).contains("[1] duplicate"));
    assert!(!stdout(&indexed).contains("[0] duplicate"));
}

#[test]
fn unsupported_loadable_entries_are_reported_and_default_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("firmware");
    let agent = temp.path().join("missing-agent");
    package(
        &path,
        vec![entry("unknown", "OTHER", 0), entry("app", "AP", 0x880000)],
    );
    let output = flash(&path, &agent, &[]);
    assert!(stderr(&output).contains("Unsupported loadable entry 0"));
    assert!(!stderr(&output).contains("Failed to read agentboot"));
    let output = flash(&path, &agent, &["--entry", "app"]);
    assert!(stderr(&output).contains("Unsupported loadable entry 0"));
    assert!(stderr(&output).contains("Failed to read agentboot"));
}

#[test]
fn all_payloads_are_checked_even_when_corrupt_metadata_is_unselected() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("firmware.hbinpkg");
    let agent = temp.path().join("missing-agent");
    package(
        &path,
        vec![
            entry("app", "AP", 0x880000),
            entry("config.json", "XPKGDCMN", 0),
        ],
    );
    let mut bytes = fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&path, bytes).unwrap();
    let output = flash(&path, &agent, &["--entry", "app"]);
    assert!(stderr(&output).contains("payload hash mismatch"));
    assert!(!stderr(&output).contains("Failed to read agentboot"));
}

#[test]
fn interactive_refuses_piped_io_and_dump_never_overwrites_host_output() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("firmware");
    let agent = temp.path().join("missing-agent");
    package(&path, vec![entry("app", "AP", 0x880000)]);
    let output = flash(&path, &agent, &["--interactive"]);
    assert!(stderr(&output).contains("requires a terminal"));
    assert!(!stderr(&output).contains("Failed to read agentboot"));
    let dump = temp.path().join("existing.bin");
    fs::write(&dump, b"keep").unwrap();
    let output = run(&[
        "dump",
        "--address",
        "0",
        "--size",
        "4",
        "--output",
        dump.to_str().unwrap(),
        "--agentboot",
        agent.to_str().unwrap(),
    ]);
    assert!(stderr(&output).contains("already exists"));
    assert_eq!(fs::read(&dump).unwrap(), b"keep");
}

#[test]
fn explicit_raw_write_warns_once_and_offline_unilog_accepts_the_new_flag() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("image.bin");
    let agent = temp.path().join("missing-agent");
    fs::write(&path, [1, 2, 3, 4]).unwrap();
    let output = run(&[
        "flash-image",
        path.to_str().unwrap(),
        "--unsafe",
        "--image-type",
        "flex-file",
        "--storage",
        "cp-flash",
        "--address",
        "0x1234",
        "--agentboot",
        agent.to_str().unwrap(),
    ]);
    assert_eq!(
        stderr(&output)
            .matches("WARNING: Addresses are passed unchanged")
            .count(),
        1
    );
    assert!(stderr(&output).contains("cp-flash, address 0x00001234 (unchanged)"));
    assert!(stderr(&output).contains("Failed to read agentboot"));
    let empty = temp.path().join("empty.capture");
    fs::write(&empty, []).unwrap();
    let output = run(&["unilog", "--decode", empty.to_str().unwrap(), "--raw"]);
    assert!(output.status.success(), "{}", stderr(&output));
}

#[test]
fn extract_saves_one_entry_of_any_class_without_overwriting() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("firmware");
    let mut config = entry("config.json", "XPKGDCMN", 0);
    config.data = Some(b"{}".to_vec());
    rehash_entry(&mut config);
    let mut second = entry("duplicate", "OTHER", 0);
    second.data = Some(vec![5, 6, 7]);
    rehash_entry(&mut second);
    package(
        &path,
        vec![config, entry("duplicate", "AP", 0x880000), second],
    );
    let extract = |flags: &[&str], name: &str| {
        let out = temp.path().join(name);
        let mut args = vec!["extract", path.to_str().unwrap()];
        args.extend(flags);
        args.extend(["--output", out.to_str().unwrap()]);
        (run(&args), out)
    };

    let (output, out) = extract(&["--entry", "config.json"], "config");
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fs::read(&out).unwrap(), b"{}");

    let (output, out) = extract(&["--entry-index", "2"], "second");
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fs::read(&out).unwrap(), [5, 6, 7]);

    for (flags, message) in [
        (["--entry", "duplicate"], "duplicate package name"),
        (["--entry", "CONFIG.json"], "no package entry named"),
        (["--entry-index", "3"], "out of range"),
    ] {
        let (output, out) = extract(&flags, "failed");
        assert!(!output.status.success());
        assert!(stderr(&output).contains(message), "{}", stderr(&output));
        assert!(!out.exists());
    }

    let (output, out) = extract(&["--entry-index", "1"], "config");
    assert!(!output.status.success());
    assert!(stderr(&output).contains("already exists"));
    assert_eq!(fs::read(&out).unwrap(), b"{}");
}

#[test]
fn extract_names_multiple_files_after_entries_and_writes_all_or_nothing() {
    let temp = tempfile::tempdir().unwrap();
    package(
        &temp.path().join("firmware"),
        vec![
            entry("config.json", "XPKGDCMN", 0),
            entry("app", "AP", 0x880000),
            entry("dir/updater", "PKGFLX", 0xa58000),
        ],
    );
    let extract = |dir: &str, flags: &[&str]| {
        let dir = temp.path().join(dir);
        fs::create_dir_all(&dir).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_ectool"))
            .current_dir(&dir)
            .args(["extract", "../firmware"])
            .args(flags)
            .output()
            .unwrap();
        let mut files: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|file| file.unwrap().file_name().into_string().unwrap())
            .collect();
        files.sort();
        (output, files)
    };

    let (output, files) = extract("all", &["--all-entries"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(files, ["app.bin", "config.json", "dir_updater.bin"]);
    assert_eq!(
        fs::read(temp.path().join("all/app.bin")).unwrap(),
        [1, 2, 3, 4]
    );

    // Selecting the same entry by name and index extracts it once.
    let (output, files) = extract(
        "union",
        &["--entry", "config.json,app", "--entry-index", "1"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(files, ["app.bin", "config.json"]);

    let (output, files) = extract("output", &["--entry-index", "0,1", "-o", "out"]);
    assert!(stderr(&output).contains("--output supports a single entry"));
    assert!(files.is_empty());

    fs::create_dir(temp.path().join("existing")).unwrap();
    fs::write(temp.path().join("existing/app.bin"), b"keep").unwrap();
    let (output, files) = extract("existing", &["--all-entries"]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("already exists; use --overwrite"));
    assert_eq!(files, ["app.bin"]);
    assert_eq!(
        fs::read(temp.path().join("existing/app.bin")).unwrap(),
        b"keep"
    );

    let (output, files) = extract("existing", &["-a", "--overwrite"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(files, ["app.bin", "config.json", "dir_updater.bin"]);
    assert_eq!(
        fs::read(temp.path().join("existing/app.bin")).unwrap(),
        [1, 2, 3, 4]
    );

    let before = fs::read(temp.path().join("firmware")).unwrap();
    let (output, _) = extract(
        "source",
        &["--entry", "app", "-o", "../firmware", "--overwrite"],
    );
    assert!(stderr(&output).contains("is the package being read"));
    assert_eq!(fs::read(temp.path().join("firmware")).unwrap(), before);
}
