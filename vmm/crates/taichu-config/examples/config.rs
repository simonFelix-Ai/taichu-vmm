// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
//! Generate a QEMU example or validate an existing JSON file and export VMM artifacts.
use std::{env, fs, path::Path};

use taichu_config::{apply_scenario, encode_h1cfg, export_system_dts, validate_config};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out = Path::new("out/config");
    fs::create_dir_all(out)?;
    let config = match env::args_os().nth(1) {
        Some(path) => serde_json::from_slice(&fs::read(path)?)?,
        None => {
            let config = apply_scenario("auto-cockpit-adas", "qemu-virt")?;
            fs::write(
                out.join("cockpit.json"),
                serde_json::to_vec_pretty(&config)?,
            )?;
            config
        }
    };
    let report = validate_config(&config);
    for diagnostic in &report.diagnostics {
        eprintln!(
            "{} {}: {}",
            diagnostic.code, diagnostic.path, diagnostic.message
        );
    }
    if !report.valid {
        return Err("invalid configuration".into());
    }
    fs::write(out.join("system.dts"), export_system_dts(&config))?;
    fs::write(out.join("system.h1cfg"), encode_h1cfg(&config)?)?;
    println!(
        "Validated {} and exported DTS and H1CFG to out/config/",
        config.board_name
    );
    Ok(())
}
