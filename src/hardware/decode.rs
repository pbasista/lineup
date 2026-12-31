use std::{
    ffi::OsString,
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};

use anyhow::{Context, Result};
use tokio::process::Command;

use super::benchmark::{H264_720P30, process};

// A normal mpv EOF or software fallback does not produce this exit status.
const VERIFIED_EXIT: i32 = 42;
const WITNESS: &str = r#"
local mp = require 'mp'
local timer, first, last, points
mp.register_event('playback-restart', function()
    if timer then return end
    timer = mp.add_periodic_timer(0.04, function()
        local pos = mp.get_property_number('time-pos')
        if not pos or mp.get_property('current-vo') ~= 'null'
            or mp.get_property('hwdec-current') ~= 'v4l2m2m-copy' then
            first, last, points = nil, nil, nil
        elseif not first then
            first, last, points = pos, pos, 1
        elseif pos > last then
            last, points = pos, points + 1
            -- With no audio or seeking, changing playback PTS means that
            -- decoded frames reached the null VO, not just that V4L2 opened.
            if points >= 3 and pos - first >= 0.65 then
                mp.commandv('quit', '42')
            end
        end
    end)
end)
"#;

pub(super) enum Smoke {
    Verified,
    TimedOut,
    NoWitness(Output),
}

pub(super) async fn verify(exe: &Path) -> bool {
    matches!(smoke(exe).await, Ok(Smoke::Verified))
}

pub(super) async fn smoke(exe: &Path) -> Result<Smoke> {
    let work = tempfile::Builder::new()
        .prefix("lineup-decode-")
        .tempdir()
        .context("could not create the decoder test workspace")?;
    let input = work.path().join("sample.mp4");
    let script = work.path().join("witness.lua");
    tokio::fs::write(&input, H264_720P30.bytes)
        .await
        .context("could not write the bundled decoder test fixture")?;
    tokio::fs::write(&script, WITNESS)
        .await
        .context("could not write the decoder test witness")?;
    let mut script_arg = OsString::from("--script=");
    script_arg.push(script);
    let mut command = Command::new(exe);
    command
        .stdin(Stdio::null())
        .args([
            "--no-config",
            "--no-ytdl",
            "--no-load-scripts",
            "--no-osc",
            "--input-terminal=no",
            "--no-resume-playback",
            "--audio-file-auto=no",
            "--sub-auto=no",
            "--sub=no",
            "--vo=null",
            "--ao=null",
            "--no-audio",
            "--hwdec=h264_v4l2m2m-v4l2m2m-copy",
            "--vd-lavc-software-fallback=no",
            // Faster than real time without letting the entire fixture run
            // between two observation ticks on a fast decoder.
            "--speed=4",
            "--framedrop=no",
            "--frames=60",
        ])
        .arg(script_arg)
        .arg("--")
        .arg(input);
    // A cancelled smoke check can otherwise overlap the first measured trial.
    Ok(
        match process::execute(&mut command, Duration::from_secs(4)).await? {
            Some(output) if output.status.code() == Some(VERIFIED_EXIT) => Smoke::Verified,
            Some(output) => Smoke::NoWitness(output),
            None => Smoke::TimedOut,
        },
    )
}
