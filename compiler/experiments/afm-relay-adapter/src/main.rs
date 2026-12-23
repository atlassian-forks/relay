use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use afm_relay_adapter_prototype::Driver;
use afm_relay_adapter_prototype::Event;
use afm_relay_adapter_prototype::Listener;
use afm_relay_adapter_prototype::Mode;
use afm_relay_adapter_prototype::Outcome;
use afm_relay_adapter_prototype::StopToken;
use afm_relay_adapter_prototype::polling_invalidations;

struct JsonListener;
impl Listener for JsonListener {
    fn event(&self, event: Event) {
        println!("{}", serde_json::to_string(&event).unwrap());
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    // Controlled same-executable boundary mode, before either runtime exists.
    if std::env::var_os("RELAY_ADAPTER_SUBPROCESS").is_some() {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args(&args)
            .env_remove("RELAY_ADAPTER_SUBPROCESS")
            .status()?;
        std::process::exit(status.code().unwrap_or(1));
    }
    let path = args.first().map(PathBuf::from).ok_or("usage: afm-relay-adapter-prototype CONFIG [--validate] [--watch] [--inspect] [--extra-header TEXT]")?;
    let has = |flag: &str| args.iter().any(|arg| arg == flag);
    let mode = if has("--validate") {
        Mode::Validate
    } else {
        Mode::Compile
    };
    let mut driver = Driver::new(path, Arc::new(JsonListener));
    if let Some(index) = args.iter().position(|arg| arg == "--extra-header") {
        driver.overrides.extra_header = Some(
            args.get(index + 1)
                .ok_or("missing header text")?
                .to_string_lossy()
                .into_owned(),
        );
    }
    if has("--inspect") {
        let config = driver.load_config(mode)?;
        println!(
            "{}",
            serde_json::json!({"projects":config.projects.len(),"sources":config.sources.len(),"header":config.header,"repersist":config.repersist_operations,"standard_persisters":config.create_operation_persister.is_some(),"extra_artifacts":config.generate_extra_artifacts.is_some()})
        );
        return Ok(());
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let ok = runtime.block_on(async {
        let stop = StopToken::default();
        let signal_stop = stop.clone();
        let signal = tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                signal_stop.request();
            }
        });
        let ok = if has("--watch") {
            let (send, receive) = tokio::sync::mpsc::channel(1);
            let invalidator = tokio::spawn(polling_invalidations(
                send,
                Duration::from_secs(2),
                stop.clone(),
            ));
            driver.watch(mode, receive, &stop).await;
            stop.request();
            invalidator.await.unwrap();
            true
        } else {
            driver.run(mode, &stop).await == Outcome::Success
        };
        signal.abort();
        let _ = signal.await;
        ok
    });
    drop(runtime);
    if !ok {
        std::process::exit(1);
    }
    Ok(())
}
