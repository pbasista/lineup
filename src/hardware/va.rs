//! Optional VA-API enumeration on DRM render nodes, without a CLI dependency.

use std::{
    ffi::{CStr, c_char, c_int, c_void},
    os::fd::AsRawFd,
};

use serde_json::{Value, json};

use super::{Codec, linux, node_status, open_node};

use crate::native::{Library, symbol};

type Display = *mut c_void;
type Query = unsafe extern "C" fn(Display, *mut c_int, *mut c_int) -> c_int;

fn profile(p: c_int) -> Option<(&'static str, &'static str)> {
    Some(match p {
        0 => ("mpeg2video", "Simple"),
        1 => ("mpeg2video", "Main"),
        2 => ("mpeg4", "Simple"),
        3 => ("mpeg4", "Advanced Simple"),
        4 => ("mpeg4", "Main"),
        5 => ("h264", "Baseline"),
        6 => ("h264", "Main"),
        7 => ("h264", "High"),
        8 => ("vc1", "Simple"),
        9 => ("vc1", "Main"),
        10 => ("vc1", "Advanced"),
        11 => ("h263", "Baseline"),
        12 => ("mjpeg", "Baseline"),
        13 => ("h264", "Constrained Baseline"),
        14 => ("vp8", "Version 0–3"),
        15 => ("h264", "Multiview High"),
        16 => ("h264", "Stereo High"),
        17 => ("hevc", "Main"),
        18 => ("hevc", "Main 10"),
        19 => ("vp9", "Profile 0"),
        20 => ("vp9", "Profile 1"),
        21 => ("vp9", "Profile 2"),
        22 => ("vp9", "Profile 3"),
        23 => ("hevc", "Main 12"),
        24 => ("hevc", "Main 4:2:2 10"),
        25 => ("hevc", "Main 4:2:2 12"),
        26 => ("hevc", "Main 4:4:4"),
        27 => ("hevc", "Main 4:4:4 10"),
        28 => ("hevc", "Main 4:4:4 12"),
        29 => ("hevc", "SCC Main"),
        30 => ("hevc", "SCC Main 10"),
        31 => ("hevc", "SCC Main 4:4:4"),
        32 => ("av1", "Main"),
        33 => ("av1", "High"),
        34 => ("hevc", "SCC Main 4:4:4 10"),
        36 => ("h264", "High 10"),
        37 => ("vvc", "Main 10"),
        38 => ("vvc", "Multilayer Main 10"),
        39 => ("av1", "Professional"),
        40 => ("h264", "High 4:2:2"),
        _ => return None,
    })
}

pub(super) fn query(mut codecs: Vec<Codec>) -> (Vec<Codec>, Value) {
    // This is only the in-process profile inventory. The external player can
    // still load VA-API and report actual decoding in the playback test.
    let evidence = enumerate(&mut codecs).unwrap_or_else(|| {
        json!({"status":"VA-API profiles not queried (libva DRM API unavailable in LineUp)","devices":[]})
    });
    (codecs, evidence)
}

fn enumerate(codecs: &mut Vec<Codec>) -> Option<Value> {
    let lib = Library::open(c"libva.so.2")?;
    let drm = Library::open(c"libva-drm.so.2")?;
    let display = symbol!(
        drm,
        c"vaGetDisplayDRM",
        unsafe extern "C" fn(c_int) -> Display
    );
    let initialize = symbol!(lib, c"vaInitialize", Query);
    let terminate = symbol!(lib, c"vaTerminate", unsafe extern "C" fn(Display) -> c_int);
    let vendor = symbol!(
        lib,
        c"vaQueryVendorString",
        unsafe extern "C" fn(Display) -> *const c_char
    );
    let max_profiles = symbol!(
        lib,
        c"vaMaxNumProfiles",
        unsafe extern "C" fn(Display) -> c_int
    );
    let max_entries = symbol!(
        lib,
        c"vaMaxNumEntrypoints",
        unsafe extern "C" fn(Display) -> c_int
    );
    let profiles = symbol!(lib, c"vaQueryConfigProfiles", Query);
    let entries = symbol!(
        lib,
        c"vaQueryConfigEntrypoints",
        unsafe extern "C" fn(Display, c_int, *mut c_int, *mut c_int) -> c_int
    );
    let mut devices = Vec::new();
    for node in linux::numbered("/dev/dri", "renderD") {
        let fd = match open_node(&node) {
            Ok(fd) => fd,
            Err(err) => {
                devices.push(json!({"node":node,"status":node_status(&err)}));
                continue;
            }
        };
        let (mut major, mut minor) = (0, 0);
        let d = unsafe { display(fd.as_raw_fd()) };
        if d.is_null() || unsafe { initialize(d, &mut major, &mut minor) } != 0 {
            if !d.is_null() {
                unsafe { terminate(d) };
            }
            devices.push(json!({"node":node,"status":"VA-API initialization failed"}));
            continue;
        }
        let name = unsafe {
            let ptr = vendor(d);
            if ptr.is_null() {
                "Unknown VA-API driver".into()
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        };
        let software = super::benchmark::is_software_renderer(&name);
        let (pmax, emax) = unsafe { (max_profiles(d), max_entries(d)) };
        let mut advertised = Vec::new();
        if (1..=512).contains(&pmax) && (1..=512).contains(&emax) {
            let (mut p, mut e) = (vec![0; pmax as usize], vec![0; emax as usize]);
            let mut used = 0;
            if unsafe { profiles(d, p.as_mut_ptr(), &mut used) } == 0 {
                for id in p.into_iter().take(used.clamp(0, pmax) as usize) {
                    let Some((codec, profile)) = profile(id) else {
                        continue;
                    };
                    if unsafe { entries(d, id, e.as_mut_ptr(), &mut used) } == 0
                        && e[..used.clamp(0, emax) as usize].contains(&1)
                    // VAEntrypointVLD (decode)
                    {
                        advertised.push(json!({"name":codec,"profile":profile}));
                        if !software {
                            Codec::advertised(
                                codecs,
                                codec,
                                format!("VA-API {profile}: {name} ({})", node.display()),
                            );
                        }
                    }
                }
            }
        }
        unsafe { terminate(d) };
        devices.push(
            json!({"node":node,"status":"advertised","driver":name,"software":software,
            "api_version":format!("{major}.{minor}"),"profiles":advertised}),
        );
    }
    Some(
        json!({"status":if devices.is_empty() { "no render nodes" } else { "queried" },"devices":devices}),
    )
}
