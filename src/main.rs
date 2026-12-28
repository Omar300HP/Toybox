#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! ToyBox Smash: a locked, fullscreen 3D keyboard-smash playground for
//! toddlers (Windows 10/11).
//!
//! Command line:
//! * (no args)            start on the Home (settings) screen
//! * `--play`             start directly in Playing (locked)
//! * `--config <path>`    settings file (created with defaults if missing)
//! * `--test-log <path>`  append E2E test lines (READY/STATE/KEY/FPS/EXIT,
//!                        SOUND/AUDIO/LOOPBACK/UI/SETTINGS/PASSWORD)
//! * `--auto-exit <secs>` failsafe: release all locks and exit after N s
//! * `--software-gpu`     force the software (WARP) adapter; works with
//!   `--selftest` and the normal app
//! * `--selftest <dir>`   offscreen render test (no window, no hooks)
//!
//! Module layout:
//! * [`app`]      winit window + event loop, glue between everything
//! * [`modes`]    pure Home / Playing / UnlockPrompt state machine
//! * [`unlock`]   invisible-password ring buffer
//! * [`kiosk`]    Win32 keyboard hook, focus/topmost, accessibility guard
//! * [`config`]   settings file + password hashing
//! * [`theme`]    Girly / Boys colors, toys and their sounds
//! * [`assets`]   embedded .glb / .wav bytes
//! * [`world`]    pure play simulation (toys, particles, letters)
//! * [`combo`]    streak / mega-celebration logic
//! * [`keymap`]   virtual-key -> char and keyboard position
//! * [`camera`]   projection and screen -> floor mapping
//! * [`spring`]   damped spring + squash/stretch helper
//! * [`model`]    glTF loading and procedural meshes
//! * [`render`]   wgpu renderer (scene + egui)
//! * [`ui`]       egui screens and floating letters
//! * [`audio`]    rodio voice pool, marimba synth, animal sounds
//! * [`loopback`] WASAPI loopback recorder (`--test-log` only)
//! * [`testlog`]  E2E test log writer
//! * [`selftest`] offscreen self-test

mod app;
mod assets;
mod audio;
mod camera;
mod combo;
mod config;
mod keymap;
mod kiosk;
mod loopback;
mod model;
mod modes;
mod render;
mod selftest;
mod spring;
mod testlog;
mod theme;
mod ui;
mod unlock;
mod world;

use std::io::Write;
use std::path::PathBuf;

/// Parsed command line.
#[derive(Debug, Default, PartialEq)]
struct Cli {
    play: bool,
    config: Option<PathBuf>,
    test_log: Option<PathBuf>,
    auto_exit: Option<f64>,
    selftest: Option<PathBuf>,
    software_gpu: bool,
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Cli, String> {
    let mut cli = Cli::default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--play" => cli.play = true,
            "--software-gpu" => cli.software_gpu = true,
            "--config" => cli.config = Some(PathBuf::from(value("--config")?)),
            "--test-log" => cli.test_log = Some(PathBuf::from(value("--test-log")?)),
            "--selftest" => cli.selftest = Some(PathBuf::from(value("--selftest")?)),
            "--auto-exit" => {
                let v = value("--auto-exit")?;
                let secs: f64 = v
                    .parse()
                    .map_err(|_| format!("--auto-exit: '{v}' is not a number"))?;
                if !(secs.is_finite() && secs > 0.0) {
                    return Err("--auto-exit must be a positive number of seconds".into());
                }
                cli.auto_exit = Some(secs);
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    Ok(cli)
}

/// On panic: release every lock first, then log the panic to
/// `%APPDATA%\ToddlerPlayground\log.txt`.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        kiosk::emergency_release();
        let dir = config::app_data_dir();
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("log.txt"))
        {
            let _ = writeln!(
                f,
                "[panic] {info}\n{}",
                std::backtrace::Backtrace::force_capture()
            );
        }
    }));
}

fn main() {
    let cli = match parse_args(std::env::args().skip(1)) {
        Ok(cli) => cli,
        Err(e) => {
            eprintln!("{e}");
            kiosk::error_box(&format!("Invalid command line: {e}"));
            std::process::exit(2);
        }
    };
    install_panic_hook();

    let code = if let Some(dir) = cli.selftest {
        match selftest::run(&dir, cli.software_gpu) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("selftest failed: {e}");
                let _ = std::fs::create_dir_all(&dir);
                let _ = std::fs::write(dir.join("report.txt"), format!("SELFTEST FAILED: {e}\n"));
                1
            }
        }
    } else {
        let opts = app::AppOptions {
            start_playing: cli.play,
            config_path: cli.config.unwrap_or_else(config::default_config_path),
            test_log: cli.test_log,
            auto_exit: cli.auto_exit,
            software_gpu: cli.software_gpu,
        };
        match app::run(opts) {
            Ok(()) => 0,
            Err(e) => {
                kiosk::emergency_release();
                kiosk::error_box(&format!("ToyBox Smash could not start.\n\n{e}"));
                1
            }
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, String> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn no_args_is_home() {
        assert_eq!(parse(&[]).unwrap(), Cli::default());
    }

    #[test]
    fn all_flags() {
        let cli = parse(&[
            "--play",
            "--config",
            "c.json",
            "--test-log",
            "l.txt",
            "--auto-exit",
            "7.5",
        ])
        .unwrap();
        assert!(cli.play);
        assert_eq!(cli.config, Some(PathBuf::from("c.json")));
        assert_eq!(cli.test_log, Some(PathBuf::from("l.txt")));
        assert_eq!(cli.auto_exit, Some(7.5));
        assert_eq!(
            parse(&["--selftest", "out"]).unwrap().selftest,
            Some(PathBuf::from("out"))
        );
    }

    #[test]
    fn software_gpu_flag() {
        assert!(!parse(&[]).unwrap().software_gpu);
        let cli = parse(&["--software-gpu", "--selftest", "out"]).unwrap();
        assert!(cli.software_gpu);
        assert_eq!(cli.selftest, Some(PathBuf::from("out")));
    }

    #[test]
    fn bad_args_rejected() {
        assert!(parse(&["--config"]).is_err());
        assert!(parse(&["--auto-exit", "soon"]).is_err());
        assert!(parse(&["--auto-exit", "-1"]).is_err());
        assert!(parse(&["--bogus"]).is_err());
    }
}
