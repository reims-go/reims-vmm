//! Bounded x64 WHP smoke test. No image, firmware, disk, network or guest input.
#[cfg(all(windows, target_arch = "x86_64"))]
mod whp;

fn main() -> std::process::ExitCode {
    #[cfg(all(windows, target_arch = "x86_64"))]
    let result = whp::probe();
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    let result: Result<(), String> = Err("requires Windows x64".to_owned());

    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("FAIL whp: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
