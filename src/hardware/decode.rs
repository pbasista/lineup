use std::{ffi::OsString, path::Path, process::Stdio, time::Duration};

use tokio::{process::Command, time::timeout};

use super::benchmark::H264_720P30;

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

pub(super) async fn verify(exe: &Path) -> bool {
    let Ok(work) = tempfile::Builder::new().prefix("lineup-decode-").tempdir() else {
        return false;
    };
    let input = work.path().join("sample.mp4");
    let script = work.path().join("witness.lua");
    if tokio::fs::write(&input, H264_720P30.bytes).await.is_err()
        || tokio::fs::write(&script, WITNESS).await.is_err()
    {
        return false;
    }
    let mut script_arg = OsString::from("--script=");
    script_arg.push(script);
    let Ok(mut child) = Command::new(exe)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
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
        .arg(input)
        .spawn()
    else {
        return false;
    };
    match timeout(Duration::from_secs(4), child.wait()).await {
        Ok(result) => result.is_ok_and(|status| status.code() == Some(VERIFIED_EXIT)),
        Err(_) => {
            let _ = child.start_kill();
            // Reap the child when possible without letting a wedged kernel
            // driver extend the probe indefinitely.
            let _ = timeout(Duration::from_millis(250), child.wait()).await;
            false
        }
    }
}
