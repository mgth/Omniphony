//! List the realtime output devices (Windows only): the ASIO drivers and the
//! WASAPI endpoints.

use anyhow::Result;

/// Execute the list-asio-devices command
///
/// Lists every output device realtime output can open, as Studio lists them:
/// the ASIO drivers, and the WASAPI endpoints, which play in shared mode. The
/// output host line is the host an output with no device named plays on.
pub fn cmd_list_asio_devices() -> Result<()> {
    let host = audio_output::sync_output::output_host_label()
        .ok_or_else(|| anyhow::anyhow!("no audio output host could be opened"))?;
    let devices = audio_output::sync_output::list_output_devices();
    let fallback = host != audio_output::host_choice::HostChoice::Asio.label();

    println!();
    println!("Output host: {host}");
    println!();

    if fallback {
        println!("No ASIO device is available, so realtime output uses WASAPI (shared mode).");
        println!("WASAPI plays through the Windows mixer: the output gets the channel count");
        println!("of the device's speaker setup in Windows sound settings, and a layout with");
        println!("more channels than that is refused. For more channels, or lower latency,");
        println!("install an ASIO driver:");
        println!("  - Manufacturer-specific drivers for your audio interface");
        println!("  - FlexASIO (universal ASIO driver)");
        println!("  - ASIO4ALL (universal ASIO driver)");
        println!();
    }

    if devices.is_empty() {
        println!("  No output devices found.");
    } else {
        println!("Available devices:");
        println!();
        for (idx, (_, label)) in devices.iter().enumerate() {
            println!("  {}. {label}", idx + 1);
        }
        println!();
        println!("Use --output-device with the exact device name to select a device.");
        if devices.iter().any(|(name, label)| name != label) {
            println!("Where a line ends with its host (\" — ASIO\", \" — WASAPI\"), the name is");
            println!("what comes before it. A WASAPI device plays in shared mode, through the");
            println!("Windows mixer.");
        }
    }

    println!();
    Ok(())
}
