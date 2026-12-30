//! Pure command-line assembly and length budgeting for the native VMM engine.
//!
//! Compiled cross-platform so startup budgeting logic and boundary tests run
//! without requiring the Linux `native` VMM feature.

use std::collections::HashSet;

use crate::vmm::{InstanceSpec, guest_args};

/// Bytes of the command line the x86_64 Linux kernel copies, NUL included
/// (`COMMAND_LINE_SIZE` in `arch/x86/include/asm/setup.h`, matching `boxlite-vmm`).
pub(crate) const MAX_CMDLINE_BYTES: usize = 2048;

/// The command line when the box brings no custom one: virtio console, reset on
/// panic and `reboot`, quiet boot without legacy timer/UART probes, KVM pvclock,
/// and `page_reporting.page_reporting_order=6` (256 KiB granularity) so
/// `virtio_balloon` reclaims fragmented blocks freed by `free_initrd_mem()`.
/// Under Linux `mm/page_reporting.c` (`PAGE_REPORTING_CAPACITY (32) << order`),
/// lowering the order from 10 to 6 lowers the expected zone reporting watermark
/// from 128 MiB to 8 MiB.
pub(crate) const DEFAULT_CMDLINE: &str = "console=hvc0 panic=-1 reboot=k quiet no_timer_check 8250.nr_uarts=0 clocksource=kvm-clock \
     page_reporting.page_reporting_order=6";

/// Kernel arguments prepended by `boxlite-vmm` when virtio-mem hotplug is enabled.
/// Must match `boxlite_vmm::devices::HOTPLUG_CMDLINE`.
pub(crate) const HOTPLUG_CMDLINE: &str =
    "memhp_default_state=online memory_hotplug.online_policy=auto-movable";

/// Virtio-MMIO window layout constants matching `boxlite_vmm::virtio::mmio`.
const MMIO_WINDOW_START: u64 = 0xd000_0000;
const MMIO_WINDOW_LEN: u64 = 0x1000;
const MMIO_FIRST_GSI: u32 = 5;

/// Whether `guest_args` still names a Unix socket for `--listen` or `--notify`,
/// as a separate argument or inside a shell command string.
pub(crate) fn needs_vsock_bridge(guest_args: &[String]) -> bool {
    ["listen", "notify"].iter().any(|arg_name| {
        let flag = format!("--{arg_name}");
        let pattern = format!("--{arg_name} unix://");
        guest_args
            .windows(2)
            .any(|pair| pair[0] == flag && pair[1].starts_with("unix://"))
            || guest_args.iter().any(|arg| arg.contains(&pattern))
    })
}

/// Linux kernel command-line ASCII whitespace (matching `isspace` in the C locale).
fn is_cmdline_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r')
}

/// Splits a custom kernel command line on the first unquoted standalone `--`
/// token into `(kernel_part, init_args, env_keys)`, extracting keys declared
/// before `--` while respecting double-quoted tokens containing spaces.
fn parse_custom_cmdline(custom: &str) -> (&str, &str, HashSet<&str>) {
    let mut keys = HashSet::new();
    let mut chars = custom.char_indices().peekable();
    while let Some(&(start, ch)) = chars.peek() {
        if is_cmdline_space(ch) {
            chars.next();
            continue;
        }
        let mut in_quotes = false;
        let mut end = custom.len();
        for (idx, c) in chars.by_ref() {
            if c == '"' {
                in_quotes = !in_quotes;
            } else if is_cmdline_space(c) && !in_quotes {
                end = idx;
                break;
            }
        }
        let token = &custom[start..end];
        if token == "--" {
            return (
                custom[..start].trim_matches(is_cmdline_space),
                custom[end..].trim_matches(is_cmdline_space),
                keys,
            );
        }
        let unquoted = token.strip_prefix('"').unwrap_or(token);
        if let Some((key, _)) = unquoted.split_once('=').filter(|(k, _)| !k.is_empty()) {
            keys.insert(key);
        }
    }
    (custom.trim_matches(is_cmdline_space), "", keys)
}

/// The kernel command line: the custom or default base, the initramfs
/// `rdinit` (when using the built-in initramfs), the agent's environment as
/// quoted `"KEY=value"` parameters, and its arguments after `--` with the
/// Unix socket URIs rewritten to the guest's vsock ports.
pub(crate) fn build_cmdline(spec: &InstanceSpec, custom: Option<&str>) -> String {
    let (kernel_part, custom_init_args, mut overridden_keys) = match custom {
        Some(raw) => parse_custom_cmdline(raw),
        None => (DEFAULT_CMDLINE, "", HashSet::new()),
    };
    let mut parts = Vec::new();
    if !kernel_part.is_empty() {
        parts.push(kernel_part.to_string());
    }
    let has_custom_initramfs = spec
        .kernel
        .as_ref()
        .and_then(|k| k.initramfs.as_ref())
        .is_some();
    if !has_custom_initramfs && !overridden_keys.contains("rdinit") {
        parts.push(format!("rdinit={}", spec.guest_entrypoint.executable));
    }
    overridden_keys.insert("rdinit");
    // Each entry is one quoted parameter, as libkrun writes it, so a space in
    // a value cannot split off a kernel parameter such as `root=`. Entries
    // with an empty key, `=` in the key, or `"` in either field are dropped:
    // the kernel has no escape for `"` and parses the first `=` as the key
    // delimiter.
    parts.extend(spec.guest_entrypoint.env.iter().filter_map(|(key, value)| {
        if overridden_keys.contains(key.as_str()) {
            return None;
        }
        if key.is_empty() || key.contains('=') || key.contains('"') || value.contains('"') {
            tracing::warn!(
                env_key = %key,
                "Skipping env var: invalid key or unquotable '\"' for kernel command line"
            );
            return None;
        }
        Some(format!("\"{key}={value}\""))
    }));
    let args = guest_args::transform_guest_args(spec.guest_entrypoint.args.clone());
    if !custom_init_args.is_empty() || !args.is_empty() {
        parts.push("--".to_string());
        if !custom_init_args.is_empty() {
            parts.push(custom_init_args.to_string());
        }
        parts.extend(args);
    }
    parts.join(" ")
}

/// Number of virtio-mmio slots `boxlite-vmm` will announce for a native `InstanceSpec`.
///
/// Mirrors the exact device order in `boxlite_vmm::devices::add_all` and
/// `crate::vmm::native::engine::build_config`:
/// disks, balloon, aggregate virtio-fs, optional vsock, optional virtio-net,
/// virtio-console, and optional virtio-mem.
fn virtio_mmio_slot_count(spec: &InstanceSpec, include_hotplug: bool) -> usize {
    let disks = spec.block_devices.devices().len();
    let balloon = 1;
    let filesystem = 1;
    let vsock = usize::from(needs_vsock_bridge(&spec.guest_entrypoint.args));
    // `vmm_spawn` populates `network_backend_spec` before the shim resolves it
    // into `network_backend_endpoint`; accept either so pre-spawn and in-shim
    // calculations agree.
    let network =
        usize::from(spec.network_backend_endpoint.is_some() || spec.network_backend_spec.is_some());
    let virtio_console = 1;
    let virtio_mem = usize::from(include_hotplug);
    disks + balloon + filesystem + vsock + network + virtio_console + virtio_mem
}

/// The full kernel command line after `boxlite-vmm` prepends hotplug defaults
/// (when enabled) and all `virtio_mmio.device=` slot announcements.
pub(crate) fn announced_cmdline(spec: &InstanceSpec, include_hotplug: bool) -> String {
    let custom = spec
        .kernel
        .as_ref()
        .and_then(|kernel| kernel.command_line.as_deref());
    let mut cmdline = build_cmdline(spec, custom);
    if include_hotplug {
        cmdline = match cmdline.as_str() {
            "" => HOTPLUG_CMDLINE.to_owned(),
            caller => format!("{HOTPLUG_CMDLINE} {caller}"),
        };
    }

    let slot_count = virtio_mmio_slot_count(spec, include_hotplug);
    if slot_count == 0 {
        return cmdline;
    }

    let mut announced = (0..slot_count)
        .map(|index| {
            let index = index as u32;
            let base = MMIO_WINDOW_START + u64::from(index) * MMIO_WINDOW_LEN;
            let gsi = MMIO_FIRST_GSI + index + u32::from(MMIO_FIRST_GSI + index >= 8);
            format!("virtio_mmio.device=4K@{base:#x}:{gsi}")
        })
        .collect::<Vec<_>>()
        .join(" ");
    if !cmdline.is_empty() {
        announced.push(' ');
        announced.push_str(&cmdline);
    }
    announced
}

/// Final byte length of the announced kernel command line for `spec`.
pub(crate) fn announced_cmdline_len(spec: &InstanceSpec, include_hotplug: bool) -> usize {
    announced_cmdline(spec, include_hotplug).len()
}

/// Whether enabling default memory hotplug pushes an otherwise valid native
/// kernel command line to or past `MAX_CMDLINE_BYTES`.
pub(crate) fn hotplug_exceeds_cmdline_budget(spec: &InstanceSpec) -> bool {
    announced_cmdline_len(spec, true) >= MAX_CMDLINE_BYTES
        && announced_cmdline_len(spec, false) < MAX_CMDLINE_BYTES
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::experimental::custom_kernel::KernelFormat;
    use crate::vmm::{BlockDevice, DiskFormat, PreparedKernel, VmmKind};

    fn native_spec_with_custom_cmdline(custom: Option<&str>) -> InstanceSpec {
        let mut spec = crate::vmm::tests::instance_spec();
        spec.engine = VmmKind::Native;
        spec.guest_rootfs = None;
        spec.kernel = Some(PreparedKernel {
            path: PathBuf::from("/tmp/vmlinux"),
            format: KernelFormat::Elf,
            initramfs: None,
            command_line: custom.map(str::to_owned),
        });
        spec
    }

    fn set_custom_cmdline_for_target_len(
        spec: &mut InstanceSpec,
        include_hotplug: bool,
        target_len: usize,
    ) {
        let base_prefix = "console=hvc0 ";
        spec.kernel.as_mut().unwrap().command_line = Some(format!("{base_prefix}a"));
        let current = announced_cmdline_len(spec, include_hotplug);
        assert!(
            target_len >= current,
            "target {target_len} smaller than base {current}"
        );
        let pad = "a".repeat(target_len - current + 1);
        spec.kernel.as_mut().unwrap().command_line = Some(format!("{base_prefix}{pad}"));
        assert_eq!(announced_cmdline_len(spec, include_hotplug), target_len);
    }

    #[test]
    fn announced_cmdline_matches_slot_order_gsi_skip_and_network_spec() {
        let mut spec = native_spec_with_custom_cmdline(Some("console=hvc0"));
        spec.block_devices.add(BlockDevice {
            block_id: "vda".into(),
            disk_path: PathBuf::from("/disks/container.qcow2"),
            read_only: false,
            format: DiskFormat::Qcow2,
        });
        spec.block_devices.add(BlockDevice {
            block_id: "vdb".into(),
            disk_path: PathBuf::from("/bases/guest.ext4"),
            read_only: true,
            format: DiskFormat::Raw,
        });
        spec.guest_entrypoint.args = vec![
            "--listen".into(),
            "unix:///tmp/box.sock".into(),
            "--notify".into(),
            "unix:///tmp/ready.sock".into(),
        ];
        spec.network_backend_spec = Some(crate::net::NetworkBackendSpec {
            socket_path: PathBuf::from("/tmp/net.sock"),
            outbound_disabled: false,
            allow_net: Vec::new().into(),
            secrets: Vec::new(),
            ca_cert_pem: None,
            ca_key_pem: None,
            rate_limit: Default::default(),
        });

        // 2 disks + balloon + fs + vsock + net + console = 7 slots (GSIs 5,6,7,9,10,11,12)
        // + virtio-mem when include_hotplug = true -> 8 slots (adds GSI 13).
        let without = announced_cmdline(&spec, false);
        assert!(without.starts_with(
            "virtio_mmio.device=4K@0xd0000000:5 \
             virtio_mmio.device=4K@0xd0001000:6 \
             virtio_mmio.device=4K@0xd0002000:7 \
             virtio_mmio.device=4K@0xd0003000:9 \
             virtio_mmio.device=4K@0xd0004000:10 \
             virtio_mmio.device=4K@0xd0005000:11 \
             virtio_mmio.device=4K@0xd0006000:12 \
             console=hvc0"
        ));

        let with = announced_cmdline(&spec, true);
        assert!(with.starts_with(&format!(
            "virtio_mmio.device=4K@0xd0000000:5 \
             virtio_mmio.device=4K@0xd0001000:6 \
             virtio_mmio.device=4K@0xd0002000:7 \
             virtio_mmio.device=4K@0xd0003000:9 \
             virtio_mmio.device=4K@0xd0004000:10 \
             virtio_mmio.device=4K@0xd0005000:11 \
             virtio_mmio.device=4K@0xd0006000:12 \
             virtio_mmio.device=4K@0xd0007000:13 \
             {HOTPLUG_CMDLINE} console=hvc0"
        )));

        // Switching from network_backend_spec to network_backend_endpoint yields the same length.
        let spec_len_with = announced_cmdline_len(&spec, true);
        spec.network_backend_spec = None;
        spec.network_backend_endpoint = Some(crate::net::NetworkBackendEndpoint::UnixSocket {
            path: PathBuf::from("/tmp/net.sock"),
            connection_type: crate::net::ConnectionType::UnixStream,
            mac_address: [0x02, 0, 0, 0, 0, 1],
        });
        assert_eq!(announced_cmdline_len(&spec, true), spec_len_with);
    }

    #[test]
    fn hotplug_budget_boundary_checks() {
        // Case 1: Fits even with hotplug (2047 bytes) -> false.
        let mut fits_with_hotplug = native_spec_with_custom_cmdline(None);
        set_custom_cmdline_for_target_len(&mut fits_with_hotplug, true, MAX_CMDLINE_BYTES - 1);
        assert!(!hotplug_exceeds_cmdline_budget(&fits_with_hotplug));

        // Case 2: Exactly hits 2048 bytes only when hotplug is added -> true.
        let mut exceeds_by_one = native_spec_with_custom_cmdline(None);
        set_custom_cmdline_for_target_len(&mut exceeds_by_one, true, MAX_CMDLINE_BYTES);
        assert!(announced_cmdline_len(&exceeds_by_one, false) < MAX_CMDLINE_BYTES);
        assert!(hotplug_exceeds_cmdline_budget(&exceeds_by_one));

        // Case 3: Without hotplug is 2047 bytes, with hotplug >= 2048 -> true.
        let mut edge_without_hotplug = native_spec_with_custom_cmdline(None);
        set_custom_cmdline_for_target_len(&mut edge_without_hotplug, false, MAX_CMDLINE_BYTES - 1);
        assert!(announced_cmdline_len(&edge_without_hotplug, true) >= MAX_CMDLINE_BYTES);
        assert!(hotplug_exceeds_cmdline_budget(&edge_without_hotplug));

        // Case 4: Already >= 2048 bytes even without hotplug -> false (let VMM reject it).
        let mut already_too_long = native_spec_with_custom_cmdline(None);
        set_custom_cmdline_for_target_len(&mut already_too_long, false, MAX_CMDLINE_BYTES);
        assert!(!hotplug_exceeds_cmdline_budget(&already_too_long));
    }

    #[test]
    fn default_cmdline_sets_page_reporting_order_and_custom_overrides_it() {
        let spec = native_spec_with_custom_cmdline(None);
        let default = build_cmdline(&spec, None);
        assert!(
            default
                .split_whitespace()
                .any(|tok| tok == "page_reporting.page_reporting_order=6"),
            "default cmdline missing page_reporting_order=6: {default}"
        );

        let custom_override = build_cmdline(
            &spec,
            Some("console=hvc0 page_reporting.page_reporting_order=9"),
        );
        assert!(
            custom_override
                .split_whitespace()
                .any(|tok| tok == "page_reporting.page_reporting_order=9"),
            "custom cmdline should keep its page_reporting_order: {custom_override}"
        );
        assert!(
            !custom_override.contains("page_reporting.page_reporting_order=6"),
            "custom cmdline should override default page_reporting_order: {custom_override}"
        );

        let custom_omitted = build_cmdline(&spec, Some("console=hvc0"));
        assert!(
            !custom_omitted.contains("page_reporting.page_reporting_order="),
            "custom cmdline should replace DEFAULT_CMDLINE completely: {custom_omitted}"
        );
    }

    #[test]
    fn default_cmdline_stays_well_under_cmdline_budget() {
        let mut spec = native_spec_with_custom_cmdline(None);
        spec.guest_entrypoint.args = vec![
            "--listen".into(),
            "unix:///tmp/box.sock".into(),
            "--notify".into(),
            "unix:///tmp/ready.sock".into(),
        ];
        spec.network_backend_spec = Some(crate::net::NetworkBackendSpec {
            socket_path: PathBuf::from("/tmp/net.sock"),
            outbound_disabled: false,
            allow_net: Vec::new().into(),
            secrets: Vec::new(),
            ca_cert_pem: None,
            ca_key_pem: None,
            rate_limit: Default::default(),
        });

        let without_hotplug = announced_cmdline_len(&spec, false);
        let with_hotplug = announced_cmdline_len(&spec, true);
        assert!(
            with_hotplug > without_hotplug,
            "hotplug cmdline should extend default cmdline: {with_hotplug} <= {without_hotplug}"
        );
        assert!(
            with_hotplug < MAX_CMDLINE_BYTES / 2,
            "default cmdline unexpectedly large: {with_hotplug} bytes (limit {MAX_CMDLINE_BYTES})"
        );
        assert!(!hotplug_exceeds_cmdline_budget(&spec));
    }
}
