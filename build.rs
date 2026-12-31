fn main() {
    esp_firmware_build::stamp_build_id(&[
        "src",
        "ui",
        "vendor",
        "Cargo.toml",
        "Cargo.lock",
        "partitions.csv",
        ".cargo",
    ]);
    esp_firmware_build::rerun_if_env_changed(&[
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
        "HOME_ASSISTANT_WEATHER",
        "CAMERA_RELAY_IP",
        "CAMERA_RELAY_TOKEN",
        "CAMERA_H264_AUTOSTART",
        "CAMERA_MJPEG_AUTOSTART",
        "REMOTE_LOG_IP",
        "REMOTE_LOG_PORT",
        "OTA_TOKEN",
        "ESP_LOG",
        "INTERCOM_DEVICE_ID",
        "INTERCOM_AUDIO_CONTROL_PORT",
        "INTERCOM_IP",
        "MIC_STREAM_IP",
        "MIC_STREAM_PORT",
        "SPEAKER_STREAM_SOURCE",
        "SPEAKER_STREAM_PORT",
        "SPEAKER_STREAM_BUFFER_MS",
    ]);
    if std::env::var_os("CARGO_FEATURE_CAMERA_H264").is_none() {
        linker_be_nice();
    }
    let password_path = ".cargo/wifi-password";
    println!("cargo:rerun-if-changed={password_path}");
    println!("cargo:rustc-check-cfg=cfg(has_wifi_password)");
    if std::path::Path::new(password_path).is_file() {
        println!("cargo:rustc-cfg=has_wifi_password");
    }
    let camera_token_path = ".cargo/camera-relay-token";
    println!("cargo:rerun-if-changed={camera_token_path}");
    println!("cargo:rustc-check-cfg=cfg(has_camera_relay_token)");
    if std::path::Path::new(camera_token_path).is_file() {
        println!("cargo:rustc-cfg=has_camera_relay_token");
    }
    if std::env::var_os("CARGO_FEATURE_CAMERA_H264").is_some() {
        build_camera_h264();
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

fn build_camera_h264() {
    use std::{env, path::PathBuf, process::Command};

    for variable in ["CAMERA_H264_LIB", "CAMERA_H264_CC", "CAMERA_H264_AR"] {
        println!("cargo:rerun-if-env-changed={variable}");
    }
    let decoder = PathBuf::from(
        env::var_os("CAMERA_H264_LIB").expect("set CAMERA_H264_LIB to esp32p4/libtinyh264.a"),
    );
    assert!(
        decoder.is_file(),
        "CAMERA_H264_LIB must point to libtinyh264.a"
    );
    println!("cargo:rerun-if-changed={}", decoder.display());
    let cc = env::var_os("CAMERA_H264_CC").unwrap_or_else(|| "riscv32-esp-elf-gcc".into());
    let ar = env::var_os("CAMERA_H264_AR").unwrap_or_else(|| "riscv32-esp-elf-ar".into());
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let object = output.join("camera_h264_port.o");
    let archive = output.join("libcamera_h264_port.a");
    assert!(
        Command::new(cc)
            .args([
                "-march=rv32imafc",
                "-mabi=ilp32f",
                "-ffreestanding",
                "-Os",
                "-c",
                "src/camera_h264_port.c",
                "-o"
            ])
            .arg(&object)
            .status()
            .expect("run RISC-V C compiler")
            .success()
    );
    assert!(
        Command::new(ar)
            .arg("crs")
            .arg(&archive)
            .arg(&object)
            .status()
            .expect("archive H.264 platform glue")
            .success()
    );
    println!(
        "cargo:rustc-link-arg-bin=p4-dev-kit={}",
        decoder.canonicalize().unwrap().display()
    );
    println!("cargo:rustc-link-arg-bin=p4-dev-kit={}", archive.display());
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
