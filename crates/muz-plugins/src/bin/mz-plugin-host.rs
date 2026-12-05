//! Child process that hosts one external plugin for an offline render; see
//! `muz_plugins::isolation`.

fn main() -> std::process::ExitCode {
    match muz_plugins::serve_plugin_host_stdio(|host, device| host.load_device(device)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("mz-plugin-host: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
