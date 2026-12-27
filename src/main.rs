use std::process::ExitCode;
use std::time::Duration;

/// Time for background work to end after a command is done, such as reading a file from a drive that
/// does not answer. Whoever waits for a hook must not have to wait for that as well.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(2);

fn main() -> ExitCode {
    fastlsp::update::remove_old_binary();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };
    let code = match runtime.block_on(fastlsp::cli::run()) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {}", err.user_message());
            ExitCode::FAILURE
        }
    };
    runtime.shutdown_timeout(SHUTDOWN_LIMIT);
    code
}
