use std::{
    fs::{self, File},
    io::Read,
    path::Path,
};

#[derive(Clone, Copy, Default, serde::Serialize)]
pub(crate) struct Reading {
    pub(crate) measured_mhz: Option<u32>,
    pub(crate) reported_mhz: Option<u32>,
    pub(crate) max_mhz: Option<u32>,
    pub(crate) temperature_c: Option<f64>,
    pub(crate) undervoltage: Option<bool>,
}

pub(crate) fn sample() -> Reading {
    let (temperature_c, undervoltage) = hwmon(Path::new("/sys/class/hwmon"));
    let mut reading = Reading {
        temperature_c: temperature_c.or_else(|| thermal_zone(Path::new("/sys/class/thermal"))),
        undervoltage,
        ..Reading::default()
    };
    if let Some(cpu) = current_cpu() {
        let policy = format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq");
        let policy = Path::new(&policy);
        reading.reported_mhz = read_value(&policy.join("scaling_cur_freq"), frequency);
        reading.max_mhz = read_value(&policy.join("cpuinfo_max_freq"), frequency);
        reading.measured_mhz = perf::measure(cpu);
    }
    reading
}

fn current_cpu() -> Option<libc::c_int> {
    // sched_getcpu returns -1 on failure and requires no arguments.
    let cpu = unsafe { libc::sched_getcpu() };
    (cpu >= 0).then_some(cpu)
}

fn read_value<T>(path: &Path, parse: impl FnOnce(&str) -> Option<T>) -> Option<T> {
    let mut buf = [0; 64];
    let len = File::open(path).ok()?.read(&mut buf).ok()?;
    if len == buf.len() {
        return None;
    }
    parse(std::str::from_utf8(&buf[..len]).ok()?.trim())
}

fn frequency(value: &str) -> Option<u32> {
    let mhz = value.parse::<u32>().ok()?.checked_add(500)? / 1_000;
    (mhz > 0).then_some(mhz)
}

fn temperature(value: &str) -> Option<f64> {
    let milli = value.parse::<i32>().ok()?;
    // Linux thermal zones can use -274000 to report an invalid temperature.
    (milli >= -273_150).then(|| f64::from(milli) / 1_000.0)
}

fn alarm(value: &str) -> Option<bool> {
    match value {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

fn hwmon(root: &Path) -> (Option<f64>, Option<bool>) {
    enum Sensor {
        Temperature(&'static str),
        Voltage,
    }
    let (mut temp, mut voltage) = (None, None);
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        let sensor = read_value(&path.join("name"), |name| match name {
            "cpu_thermal" | "coretemp" => Some(Sensor::Temperature("temp1_input")),
            // Tdie is a physical temperature; Tctl may include a control offset.
            "k10temp" => Some(Sensor::Temperature("temp2_input")),
            "rpi_volt" => Some(Sensor::Voltage),
            _ => None,
        });
        match sensor {
            Some(Sensor::Voltage) if voltage.is_none() => {
                voltage = read_value(&path.join("in0_lcrit_alarm"), alarm);
            }
            Some(Sensor::Temperature(input)) if temp.is_none() => {
                temp = read_value(&path.join(input), temperature);
            }
            _ => {}
        }
        if temp.is_some() && voltage.is_some() {
            break;
        }
    }
    (temp, voltage)
}

fn thermal_zone(root: &Path) -> Option<f64> {
    fs::read_dir(root).ok()?.flatten().find_map(|entry| {
        let path = entry.path();
        if !path
            .file_name()?
            .as_encoded_bytes()
            .starts_with(b"thermal_zone")
        {
            return None;
        }
        read_value(&path.join("type"), |kind| {
            matches!(kind, "cpu-thermal" | "cpu_thermal" | "x86_pkg_temp").then_some(())
        })?;
        read_value(&path.join("temp"), temperature)
    })
}

mod perf {
    use std::{
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
        time::{Duration, Instant},
    };

    const WINDOW: Duration = Duration::from_millis(1);
    const MAX_WINDOW: Duration = Duration::from_millis(2);

    #[repr(C)]
    struct PerfEventAttr {
        event_type: u32,
        size: u32,
        config: u64,
        sample_period: u64,
        sample_type: u64,
        read_format: u64,
        flags: u64,
        wakeup_events: u32,
        bp_type: u32,
        config1: u64,
    }

    const _: () = assert!(size_of::<PerfEventAttr>() == 64); // PERF_ATTR_SIZE_VER0

    fn open_cycles(cpu: libc::c_int) -> Option<OwnedFd> {
        const PERF_TYPE_HARDWARE: u32 = 0;
        const PERF_COUNT_HW_CPU_CYCLES: u64 = 0;
        const PERF_FORMAT_TOTAL_TIME_ENABLED: u64 = 1 << 0;
        const PERF_FORMAT_TOTAL_TIME_RUNNING: u64 = 1 << 1;
        const PERF_FLAG_FD_CLOEXEC: libc::c_ulong = 1 << 3;
        const EXCLUDE_KERNEL: u64 = 1 << 5;
        const EXCLUDE_HV: u64 = 1 << 6;

        let attr = PerfEventAttr {
            event_type: PERF_TYPE_HARDWARE,
            size: size_of::<PerfEventAttr>() as u32,
            config: PERF_COUNT_HW_CPU_CYCLES,
            sample_period: 0,
            sample_type: 0,
            read_format: PERF_FORMAT_TOTAL_TIME_ENABLED | PERF_FORMAT_TOTAL_TIME_RUNNING,
            flags: EXCLUDE_KERNEL | EXCLUDE_HV,
            wakeup_events: 0,
            bp_type: 0,
            config1: 0,
        };
        // Count only this thread on the CPU whose policy we read, not other tasks.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_perf_event_open,
                &raw const attr,
                0 as libc::c_int,
                cpu,
                -1 as libc::c_int,
                PERF_FLAG_FD_CLOEXEC,
            )
        };
        // On success the syscall returns a new, owned file descriptor.
        (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
    }

    fn read_cycles(fd: &OwnedFd) -> Option<[u64; 3]> {
        let mut values = [0; 3];
        let len = size_of_val(&values);
        // PERF_FORMAT_TOTAL_TIME_{ENABLED,RUNNING} writes three native-endian u64s.
        let count = unsafe { libc::read(fd.as_raw_fd(), values.as_mut_ptr().cast(), len) };
        (count == len as libc::ssize_t).then_some(values)
    }

    fn context_switches() -> Option<(libc::c_long, libc::c_long)> {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        // On success getrusage initializes the struct for the calling thread.
        if unsafe { libc::getrusage(libc::RUSAGE_THREAD, usage.as_mut_ptr()) } != 0 {
            return None;
        }
        let usage = unsafe { usage.assume_init() };
        Some((usage.ru_nvcsw, usage.ru_nivcsw))
    }

    pub(super) fn measure(cpu: libc::c_int) -> Option<u32> {
        // These PMUs provide actual core cycles, and the UAPI flag layout below is little-endian.
        if !cfg!(all(
            target_endian = "little",
            any(
                target_arch = "aarch64",
                target_arch = "arm",
                target_arch = "x86_64",
                target_arch = "x86"
            )
        )) || super::current_cpu()? != cpu
        {
            return None;
        }
        let fd = open_cycles(cpu)?;
        let switches = context_switches()?;
        let before = read_cycles(&fd)?;
        let start = Instant::now();
        let elapsed = loop {
            // Keep the window mostly in userspace even if Instant needs a syscall.
            for i in 0..256 {
                std::hint::black_box(i);
            }
            let elapsed = start.elapsed();
            if elapsed >= WINDOW {
                break elapsed;
            }
        };
        let after = read_cycles(&fd)?;
        if context_switches()? != switches || super::current_cpu()? != cpu {
            return None;
        }
        estimate_mhz(before, after, elapsed)
    }

    fn estimate_mhz(
        [start_cycles, start_enabled, start_running]: [u64; 3],
        [end_cycles, end_enabled, end_running]: [u64; 3],
        elapsed: Duration,
    ) -> Option<u32> {
        if !(WINDOW..=MAX_WINDOW).contains(&elapsed) {
            return None;
        }
        let enabled = end_enabled.checked_sub(start_enabled)?;
        let running = end_running.checked_sub(start_running)?;
        let wall_ns = elapsed.as_nanos() as u64;
        // Do not scale multiplexed counts. Allow a little overhead around the timed loop.
        if running != enabled || running.abs_diff(wall_ns) > wall_ns / 20 {
            return None;
        }
        let cycles = end_cycles.checked_sub(start_cycles)?;
        let mhz = cycles.checked_mul(1_000)?.checked_add(running / 2)? / running;
        (10..=10_000).contains(&mhz).then_some(mhz as u32)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn estimates_core_cycles_from_the_interval_not_event_totals() {
            assert_eq!(
                estimate_mhz(
                    [8_000_000, 20_000_000, 10_000_000],
                    [8_607_520, 21_010_000, 11_010_000],
                    WINDOW
                ),
                Some(602)
            );
        }

        #[test]
        fn rejects_multiplexed_delayed_and_invalid_measurements() {
            let before = [10, 10, 10];
            for after in [
                [600_010, 1_000_010, 999_010], // multiplexed
                [600_010, 500_010, 500_010],   // PMU clock disagrees with wall time
                [600_010, 10, 10],             // never ran
                [600_010, 9, 9],               // clock moved backwards
                [9, 1_000_010, 1_000_010],     // count moved backwards
                [10, 1_000_010, 1_000_010],    // no cycles
                [u64::MAX, 1_000_010, 1_000_010],
            ] {
                assert_eq!(estimate_mhz(before, after, WINDOW), None);
            }
            assert_eq!(
                estimate_mhz(
                    before,
                    [1_800_010, 3_000_010, 3_000_010],
                    Duration::from_millis(3)
                ),
                None
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kernel_units_and_distinguishes_unavailable_values() {
        assert_eq!(frequency("1199500"), Some(1200));
        assert_eq!(frequency("0"), None);
        assert_eq!(frequency("-600000"), None);
        assert_eq!(frequency("4294967295"), None);
        assert_eq!(temperature("43123"), Some(43.123));
        assert_eq!(temperature("-1000"), Some(-1.0));
        assert_eq!(temperature("-274000"), None);
        assert_eq!(temperature("NaN"), None);
        assert_eq!(alarm("0"), Some(false));
        assert_eq!(alarm("1"), Some(true));
        assert_eq!(alarm("2"), None);
    }

    #[test]
    fn does_not_use_unrelated_hwmon_devices_for_cpu_health() {
        let root = tempfile::tempdir().unwrap();
        let unrelated = root.path().join("hwmon0");
        fs::create_dir(&unrelated).unwrap();
        fs::write(unrelated.join("name"), "nvme\n").unwrap();
        fs::write(unrelated.join("temp1_input"), "50000\n").unwrap();
        fs::write(unrelated.join("in0_lcrit_alarm"), "1\n").unwrap();
        assert_eq!(hwmon(root.path()), (None, None));
        let cpu = root.path().join("hwmon1");
        fs::create_dir(&cpu).unwrap();
        fs::write(cpu.join("name"), "cpu_thermal\n").unwrap();
        fs::write(cpu.join("temp1_input"), "42000\n").unwrap();
        let voltage = root.path().join("hwmon2");
        fs::create_dir(&voltage).unwrap();
        fs::write(voltage.join("name"), "rpi_volt\n").unwrap();
        assert_eq!(hwmon(root.path()), (Some(42.0), None));
        fs::write(voltage.join("in0_lcrit_alarm"), "0\n").unwrap();
        assert_eq!(hwmon(root.path()), (Some(42.0), Some(false)));
    }
}
