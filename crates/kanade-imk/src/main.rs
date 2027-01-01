#![cfg_attr(
    not(test),
    deny(
        clippy::print_stdout,
        clippy::print_stderr,
        clippy::dbg_macro,
        clippy::disallowed_types
    )
)]
fn main() {
    #[cfg(target_os = "macos")]
    {
        let register = std::env::args().any(|arg| arg == "--register-input-source");
        if register || std::env::args().any(|arg| arg == "--input-source-status") {
            let enable = register && std::env::args().any(|arg| arg == "--enable");
            #[allow(
                clippy::print_stdout,
                clippy::print_stderr,
                reason = "registration CLI only, before starting the input method"
            )]
            match kanade_imk::registration::inspect(register, enable) {
                Ok(status) => println!(
                    "{}",
                    serde_json::to_string(&status).expect("registration status")
                ),
                Err(error) => {
                    eprintln!("kanade-imk: {error}");
                    if let Some(pending) =
                        error.downcast_ref::<kanade_imk::registration::RegistrationPending>()
                    {
                        println!("{}", serde_json::json!({ "registration_error": pending.0 }));
                        std::process::exit(75);
                    }
                    std::process::exit(1);
                }
            }
        } else if kanade_imk::native::run().is_err() {
            #[allow(clippy::print_stderr, reason = "fixed failure message without input")]
            {
                eprintln!("kanade-imk: could not run the input method");
            }
            std::process::exit(1);
        }
    }
    #[cfg(not(target_os = "macos"))]
    #[allow(clippy::print_stderr, reason = "fixed unsupported platform message")]
    {
        eprintln!("kanade-imk requires macOS");
    }
}
