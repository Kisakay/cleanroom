//! Helpers that run the command line, in process or through the built binary.

use cleanroom_testkit::Env;
use serde_json::Value;

/// Runs the real binary with an isolated log folder and HOME and returns its standard output.
pub fn binary(env: &Env, args: &[&str]) -> String {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_cleanroom"))
        .args(args)
        .env("XDG_STATE_HOME", env.path().join("state"))
        .env("LOCALAPPDATA", env.path().join("state"))
        .env("HOME", env.path().join("home"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
    stdout
}

/// Equivalent of cleanroom.cli.main(argv): returns the result dictionary.
pub fn main(args: &[&str]) -> Value {
    let mut argv = vec!["cleanroom".to_string()];
    argv.extend(args.iter().map(|a| a.to_string()));
    cleanroom::cli::run(argv).unwrap()
}
