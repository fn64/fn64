#[path = "../build.rs"]
pub mod shell;

#[cfg(not(feature = "cold-host-lookup"))]
use shell::main;

#[cfg(feature = "cold-host-lookup")]
mod cold;

#[cfg(feature = "cold-host-lookup")]
fn main() {
    assert!(
        std::env::var("FN64_RECOMP").as_deref() == Ok("rs"),
        "cold shell: FN64_RECOMP=rs is required"
    );
    shell::build(Some(cold::generate));
}
