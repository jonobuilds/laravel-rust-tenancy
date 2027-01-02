//! The framework's Reverb server, for `tests/broadcast_reverb.rs`. The test builds it and runs
//! `reverb_server reverb:start --host 127.0.0.1 --port 0`.
//!
//! It exits as soon as its standard input closes. The test holds the other end, so the server
//! stops when the test ends, panics or is killed, and never outlives it.

use std::io::Read as _;
use std::process::ExitCode;

use laravel::config::reverb::App;

fn main() -> ExitCode {
    std::thread::spawn(|| {
        let mut sink = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut sink);
        std::process::exit(0);
    });
    laravel::Application::configure()
        .with_config(|config, _env| {
            // A tenant's own application, beside the shared one from the environment.
            config.reverb.apps.push(App::new(
                "tenancy-own",
                "tenancy-own-key",
                "tenancy-own-secret",
            ));
        })
        .run()
}
