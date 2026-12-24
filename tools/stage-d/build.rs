// Keep a private replay tied to the same Git revision as the desktop recording.
fn main() {
    #[cfg(feature = "play-checks")]
    {
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git").args(args).output().ok()?;
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        };
        if let Some(sha) = git(&["rev-parse", "--verify", "HEAD"]) {
            println!("cargo:rustc-env=FN64_BUILD_SHA={sha}");
            for name in [
                Some("HEAD".to_owned()),
                git(&["symbolic-ref", "-q", "HEAD"]),
            ]
            .into_iter()
            .flatten()
            {
                if let Some(path) = git(&["rev-parse", "--git-path", &name]) {
                    println!("cargo:rerun-if-changed={path}");
                }
            }
        }
    }
}
