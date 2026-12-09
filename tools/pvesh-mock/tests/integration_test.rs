use std::process::Command;

#[test]
fn test_pvesh_mock_runs() {
    // The binaries live in the profile directory (`target/debug`); the test
    // executable sits below it, in `deps/` (classic Cargo layout) or in
    // `build/<package>/<hash>/out/` (newer build-dir layout).
    let exe = std::env::current_exe().unwrap();
    let bin = exe
        .ancestors()
        .skip(1)
        .map(|dir| dir.join("pvesh-mock"))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| panic!("pvesh-mock not found above {}", exe.display()));

    let output = Command::new(bin)
        .arg("--help")
        .output()
        .expect("Failed to run pvesh-mock");

    assert!(output.status.success());
}
