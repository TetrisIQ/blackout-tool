//! `kit self-update` end to end: the real binary, copied into a temp folder so it can replace
//! itself, talks to a local stand-in for GitHub (release list plus files). Touches nothing
//! outside the temp dir.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};

use sha2::{Digest, Sha256};

fn sha(b: &[u8]) -> String {
    Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

/// Serves `routes` (path -> body) on 127.0.0.1 until the process ends.
fn serve(routes: HashMap<String, Vec<u8>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let mut conn = conn;
            let mut line = String::new();
            let mut reader = BufReader::new(conn.try_clone().unwrap());
            reader.read_line(&mut line).unwrap();
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).unwrap();
                if h.trim().is_empty() {
                    break;
                }
            }
            let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
            let (status, body) = match routes.get(&path) {
                Some(b) => ("200 OK", b.clone()),
                None => ("404 Not Found", Vec::new()),
            };
            let _ = write!(
                conn,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = conn.write_all(&body);
        }
    });
    base
}

/// A release archive whose `kit` is a script that reports `version`.
fn archive(version: &str, with_gui: bool) -> Vec<u8> {
    let script = format!("#!/bin/sh\necho \"kit {version}\"\n");
    let mut tar = tar::Builder::new(Vec::new());
    let mut add = |name: &str, data: &[u8]| {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o755);
        h.set_cksum();
        tar.append_data(&mut h, name, data).unwrap();
    };
    add("kit", script.as_bytes());
    if with_gui {
        add("kit-gui", b"#!/bin/sh\necho new window\n");
    }
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

struct Setup {
    _tmp: tempfile::TempDir,
    bin: std::path::PathBuf,
    config: std::path::PathBuf,
    api: String,
}

/// `kit` copied to `<tmp>/bin/kit` (plus a stand-in `kit-gui`), and a server with two releases:
/// stable 7.0.0 and beta 8.0.0-beta.1.
fn setup(tamper: bool) -> Setup {
    let tmp = tempfile::tempdir().unwrap();
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let bin = bin_dir.join("kit");
    std::fs::copy(env!("CARGO_BIN_EXE_kit"), &bin).unwrap();
    std::fs::write(bin_dir.join("kit-gui"), "old window").unwrap();

    let arch = emergency_kit::selfupdate::arch();
    let mut routes = HashMap::new();
    let mut releases = Vec::new();
    // The base URL is not known before the server starts; use a placeholder and fill it in.
    for (tag, version, pre) in [
        ("v7.0.0", "7.0.0", false),
        ("v8.0.0-beta.1", "8.0.0-beta.1", true),
    ] {
        let name = emergency_kit::selfupdate::asset_name(version, arch);
        let data = archive(version, true);
        let digest = if tamper { "0".repeat(64) } else { sha(&data) };
        routes.insert(format!("/dl/{tag}/{name}"), data);
        routes.insert(
            format!("/dl/{tag}/{name}.sha256"),
            format!("{digest}  {name}\n").into_bytes(),
        );
        releases.push(format!(
            r#"{{"tag_name":"{tag}","prerelease":{pre},"draft":false,"body":"notes {tag}",
               "html_url":"http://example.invalid/{tag}",
               "assets":[{{"name":"{name}","browser_download_url":"@BASE@/dl/{tag}/{name}","size":10}},
                         {{"name":"{name}.sha256","browser_download_url":"@BASE@/dl/{tag}/{name}.sha256","size":90}}]}}"#
        ));
    }
    // The asset URLs need the address of the file server, so the list is served by a second one.
    let files = serve(routes);
    let list = format!("[{}]", releases.join(",")).replace("@BASE@", &files);
    let api = serve(HashMap::from([("/releases".to_string(), list.into_bytes())])) + "/releases";
    Setup {
        config: tmp.path().join("config"),
        _tmp: tmp,
        bin,
        api,
    }
}

fn kit(s: &Setup, args: &[&str]) -> Output {
    Command::new(&s.bin)
        .arg("self-update")
        .args(args)
        .env("XDG_CONFIG_HOME", &s.config)
        .env("KIT_UPDATE_API", &s.api)
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn read(p: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(p).unwrap()).into_owned()
}

#[test]
fn stable_beta_check_and_install() {
    let s = setup(false);

    // Stable channel: the pre-release is not offered.
    let out = kit(&s, &["check"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let t = text(&out.stdout);
    assert!(
        t.contains("stable channel") && t.contains("update available: 7.0.0"),
        "{t}"
    );
    assert!(!t.contains("8.0.0"), "{t}");

    let json = kit(&s, &["check", "--json"]);
    let report: emergency_kit::selfupdate::Report = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(report.update.unwrap().version, "7.0.0");

    // Beta channel: the newest release of all, marked as beta.
    assert!(text(&kit(&s, &["channel", "beta"]).stdout).contains("channel: beta"));
    assert_eq!(text(&kit(&s, &["channel"]).stdout).trim(), "beta");
    let t = text(&kit(&s, &["check"]).stdout);
    assert!(
        t.contains("update available: 8.0.0-beta.1 (beta)") && t.contains("notes v8.0.0-beta.1"),
        "{t}"
    );

    // Installing replaces kit and kit-gui next to it, and says so.
    let out = kit(&s, &["install"]);
    assert!(out.status.success(), "{}{}", text(&out.stdout), text(&out.stderr));
    let t = text(&out.stdout);
    assert!(t.contains("updated to 8.0.0-beta.1"), "{t}");
    assert!(read(&s.bin).contains("echo \"kit 8.0.0-beta.1\""));
    assert!(read(&s.bin.with_file_name("kit-gui")).contains("new window"));
    assert_eq!(
        std::fs::read_dir(s.bin.parent().unwrap()).unwrap().count(),
        2,
        "no staging files left"
    );
}

#[test]
fn a_bad_checksum_is_refused_and_nothing_changes() {
    let s = setup(true);
    let before = std::fs::read(&s.bin).unwrap();
    let out = kit(&s, &["install"]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("checksum"), "{}", text(&out.stderr));
    assert_eq!(std::fs::read(&s.bin).unwrap(), before);
    assert_eq!(read(&s.bin.with_file_name("kit-gui")), "old window");
}

#[test]
fn offline_and_foreign_urls_are_refused() {
    let s = setup(false);
    let out = Command::new(&s.bin)
        .args(["--offline", "self-update", "check"])
        .env("XDG_CONFIG_HOME", &s.config)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("--offline"));
    let out = Command::new(&s.bin)
        .args(["self-update", "check"])
        .env("XDG_CONFIG_HOME", &s.config)
        .env("KIT_UPDATE_API", "http://example.com/releases")
        .output()
        .unwrap();
    assert!(
        text(&out.stderr).contains("must be https://"),
        "{}",
        text(&out.stderr)
    );
}
