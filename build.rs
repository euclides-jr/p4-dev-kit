fn main() {
    // Stamps crash records so they can be matched to the ELF that produced
    // them. Any rerun-if line disables Cargo's default "rerun on any change",
    // so list every input of the firmware here.
    for path in [
        "src",
        "ui",
        "vendor",
        "Cargo.toml",
        "Cargo.lock",
        "partitions.csv",
        ".cargo",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    // Build-time settings read with option_env!: a new value is a new build.
    for variable in [
        "P4_WIFI_SSID",
        "NTP_SERVER",
        "CLOCK_TZ",
        "SENDSPIN_SERVER_IP",
        "SENDSPIN_IDENTITY_KEY",
        "MUSIC_ASSISTANT_IP",
        "MUSIC_ASSISTANT_PLAYER_ID",
        "MUSIC_ASSISTANT_TOKEN",
        "HOME_ASSISTANT_IP",
        "HOME_ASSISTANT_TOKEN",
        "REMOTE_LOG_IP",
        "REMOTE_LOG_PORT",
        "ESP_LOG",
        "INTERCOM_DEVICE_ID",
        "INTERCOM_AUDIO_CONTROL_PORT",
        "INTERCOM_IP",
        "MIC_STREAM_IP",
        "MIC_STREAM_PORT",
        "SPEAKER_STREAM_SOURCE",
        "SPEAKER_STREAM_PORT",
        "SPEAKER_STREAM_BUFFER_MS",
    ] {
        println!("cargo:rerun-if-env-changed={variable}");
    }
    let build_id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("build clock must be after the Unix epoch")
        .as_millis();
    println!("cargo:rustc-env=FIRMWARE_BUILD_ID={build_id}");
    linker_be_nice();
    let password_path = ".cargo/wifi-password";
    println!("cargo:rerun-if-changed={password_path}");
    println!("cargo:rustc-check-cfg=cfg(has_wifi_password)");
    if std::path::Path::new(password_path).is_file() {
        println!("cargo:rustc-cfg=has_wifi_password");
    }
    slint_build::compile_with_config(
        "ui/demo.slint",
        slint_build::CompilerConfiguration::new()
            .embed_resources(slint_build::EmbedResourcesKind::EmbedForSoftwareRenderer),
    )
    .expect("compile Slint demo");
    // make sure linkall.x is the last linker script (otherwise might cause problems with flip-link)
    println!("cargo:rustc-link-arg=-Tlinkall.x");
}

fn linker_be_nice() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() > 1 {
        let kind = &args[1];
        let what = &args[2];

        match kind.as_str() {
            "undefined-symbol" => match what.as_str() {
                what if what.starts_with("_defmt_") => {
                    eprintln!();
                    eprintln!(
                        "💡 `defmt` not found - make sure `defmt.x` is added as a linker script and you have included `use defmt_rtt as _;`"
                    );
                    eprintln!();
                }
                "_stack_start" => {
                    eprintln!();
                    eprintln!("💡 Is the linker script `linkall.x` missing?");
                    eprintln!();
                }
                what if what.starts_with("esp_rtos_") => {
                    eprintln!();
                    eprintln!(
                        "💡 `esp-radio` has no scheduler enabled. Make sure you have initialized `esp-rtos` or provided an external scheduler."
                    );
                    eprintln!();
                }
                "embedded_test_linker_file_not_added_to_rustflags" => {
                    eprintln!();
                    eprintln!(
                        "💡 `embedded-test` not found - make sure `embedded-test.x` is added as a linker script for tests"
                    );
                    eprintln!();
                }
                "free"
                | "malloc"
                | "calloc"
                | "get_free_internal_heap_size"
                | "malloc_internal"
                | "realloc_internal"
                | "calloc_internal"
                | "free_internal" => {
                    eprintln!();
                    eprintln!(
                        "💡 Did you forget the `esp-alloc` dependency or didn't enable the `compat` feature on it?"
                    );
                    eprintln!();
                }
                _ => (),
            },
            // we don't have anything helpful for "missing-lib" yet
            _ => {
                std::process::exit(1);
            }
        }

        std::process::exit(0);
    }

    println!(
        "cargo:rustc-link-arg=--error-handling-script={}",
        std::env::current_exe().unwrap().display()
    );
}
