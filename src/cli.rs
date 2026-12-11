//! Headless mode, for studio servers, racks and transmitter sites: `airlink --headless [options]`.

use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use crate::codec::CodecKind;
use crate::engine::{self, ClockMode, Direction, Link, LinkConfig};
use crate::{audio, Res};

const USAGE: &str = "\
AirLink — low-latency IP audio link (talkback or STL)

Run with no arguments for the GUI. Any option runs headless.

USAGE:
  airlink --headless [OPTIONS]

EXAMPLES:
  Two-way talkback
    studio:  airlink --headless
    remote:  airlink --peer studio.example.com

  STL (studio -> transmitter), transmitter dials in, so no port forward is needed there
    studio:       airlink --send --stl --key s3cret
    transmitter:  airlink --receive --stl --key s3cret --peer studio.example.com

  STL over two networks (fibre + 4G) at the transmitter
    airlink --receive --stl --key s3cret --peer studio.example.com \\
            --via 192.168.1.20 --via 10.64.12.7

DIRECTION:
      --send               One-way sender (studio end of an STL)
      --receive            One-way receiver (transmitter end)
                           (default: two-way)

NETWORK:
  -p, --peer HOST[:PORT]   The other end. Repeat for several. Omit to wait to be contacted.
  -b, --bind ADDR:PORT     Local address/port                 [default: 0.0.0.0:5004]
      --via IP             Bind a network path to this local address. Repeat for
                           bonding: every packet goes out on every path.
  -k, --key PASSPHRASE     Shared key; both ends must match. Stops strangers joining.

AUDIO:
      --stl                STL profile: Opus 256k stereo, 5 ms, 20 ms buffer, redundancy 1
  -c, --codec opus|pcm     opus = Opus CELT low-delay, pcm = 24-bit linear  [default: opus]
      --bitrate KBPS       Opus bitrate, 6-510                [default: 256]
  -f, --frame MS           Frame size: 2.5, 5, 10 or 20       [default: 5]
      --channels 1|2       Mono or stereo                     [default: 2]
  -j, --jitter MS          Fixed jitter buffer (sets the delay) [default: 20]
  -r, --redundancy N       Re-send previous N frames in each packet, 0-3
                                                [default: 1 for opus, 0 for pcm]
      --clock recover|locked
                           recover: follow the sender's clock by resampling (any soundcard)
                           locked: both ends on an external clock (GPS word clock)
                                                [default: recover]
  -i, --input NAME         Input device (name or part of it)  [default: system default]
  -o, --output NAME        Output device (name or part of it) [default: system default]
      --buffer SAMPLES     Soundcard buffer size              [default: one frame]

MONITORING:
      --alarm-cmd CMD      Run CMD on link_up / link_down / silence / audio_ok
                           (env AIRLINK_EVENT, AIRLINK_DETAIL), e.g.
                           --alarm-cmd 'curl -s -d \"$AIRLINK_EVENT: $AIRLINK_DETAIL\" ntfy.sh/mystl'
      --status-file PATH   Write JSON status every second (delay, buffer, loss, drift…)
      --silence SECS       Silence alarm after SECS below -50 dBFS [default: 10]

  -l, --list               List audio devices and exit
      --headless           Run without the GUI
  -h, --help               Show this help
";

fn val(it: &mut impl Iterator<Item = String>, name: &str) -> Res<String> {
    it.next().ok_or_else(|| format!("{name} needs a value").into())
}

pub fn parse(args: Vec<String>) -> Res<Option<LinkConfig>> {
    let mut c = LinkConfig::default();
    let mut redundancy = None;
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--send" => c.direction = Direction::Send,
            "--receive" => c.direction = Direction::Receive,
            "--duplex" => c.direction = Direction::Duplex,
            "-p" | "--peer" => c.peers.push(engine::resolve(&val(&mut it, &a)?)?),
            "-b" | "--bind" => c.bind = engine::resolve(&val(&mut it, &a)?)?,
            "--via" => {
                let v = val(&mut it, &a)?;
                c.vias.push(v.parse().map_err(|_| format!("--via needs a local IP address, got '{v}'"))?)
            }
            "-k" | "--key" => c.key = Some(val(&mut it, &a)?),
            "--stl" => c.apply_stl_profile(),
            "-c" | "--codec" => {
                c.codec = match val(&mut it, &a)?.to_lowercase().as_str() {
                    "opus" => CodecKind::Opus,
                    "pcm" | "l24" => CodecKind::Pcm24,
                    other => return Err(format!("unknown codec '{other}' (opus|pcm)").into()),
                }
            }
            "--bitrate" => c.bitrate = val(&mut it, &a)?.parse()?,
            "-f" | "--frame" => c.frame_ms = val(&mut it, &a)?.parse()?,
            "--channels" => c.channels = val(&mut it, &a)?.parse()?,
            "-j" | "--jitter" => c.jitter_ms = val(&mut it, &a)?.parse()?,
            "-r" | "--redundancy" => redundancy = Some(val(&mut it, &a)?.parse()?),
            "--clock" => {
                c.clock = match val(&mut it, &a)?.to_lowercase().as_str() {
                    "recover" => ClockMode::Recover,
                    "locked" | "gps" | "external" => ClockMode::Locked,
                    other => return Err(format!("unknown clock mode '{other}' (recover|locked)").into()),
                }
            }
            "-i" | "--input" => c.input = Some(val(&mut it, &a)?),
            "-o" | "--output" => c.output = Some(val(&mut it, &a)?),
            "--buffer" => c.buffer = Some(val(&mut it, &a)?.parse()?),
            "--alarm-cmd" => c.alarm_cmd = Some(val(&mut it, &a)?),
            "--status-file" => c.status_file = Some(PathBuf::from(val(&mut it, &a)?)),
            "--silence" => c.silence_secs = val(&mut it, &a)?.parse()?,
            "--headless" => {}
            "-l" | "--list" => {
                let host = cpal::default_host();
                println!("Input devices:");
                for n in audio::device_names(&host, true) {
                    println!("  {n}");
                }
                println!("Output devices:");
                for n in audio::device_names(&host, false) {
                    println!("  {n}");
                }
                return Ok(None);
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(None);
            }
            other => return Err(format!("unknown option '{other}' (see --help)").into()),
        }
    }
    if let Some(r) = redundancy {
        c.redundancy = r;
    } else if c.codec == CodecKind::Pcm24 {
        c.redundancy = 0;
    }
    Ok(Some(c))
}

pub fn run(args: Vec<String>) -> Res<()> {
    let Some(c) = parse(args)? else { return Ok(()) };
    let link = Link::start(&c)?;
    let i = &link.info;
    println!("AirLink v{} (headless, {})", env!("CARGO_PKG_VERSION"), i.direction.name());
    if let Some(s) = &i.send {
        println!("  Send     {s}");
    }
    if let Some(s) = &i.input {
        println!("  Input    {s}");
    }
    if let Some(s) = &i.output {
        println!("  Output   {s}");
    }
    println!("  Latency  {} — {}", fmt_ms(i.base_latency_ms), i.latency_detail);
    println!(
        "  Clock    {}",
        match c.clock {
            ClockMode::Recover => "recovering sender's clock (resampling)",
            ClockMode::Locked => "locked to external reference (no resampling)",
        }
    );
    for l in &i.locals {
        println!("  Path     {l}");
    }
    match c.peers.is_empty() {
        false => println!(
            "  Peer     {}",
            c.peers.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", ")
        ),
        true => println!("  Waiting for the other end to connect…"),
    }
    if c.key.is_none() {
        println!("  Note     no --key set: anyone who can reach this port can connect");
    }
    if let Some(w) = &i.warning {
        println!("  Warning  {w}");
    }
    println!();

    let s = &link.stats;
    let mut last = (0u64, 0u64, 0u64);
    let mut last_paths: Vec<u64> = vec![0; s.path_rx.len()];
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let peer = link.peers().first().map(|a| a.to_string()).unwrap_or_else(|| "—".into());
        let delay = link.delay_ms().map(|d| format!("{d:.1} ms")).unwrap_or_else(|| "—".into());
        let line = if i.direction.receives() {
            let now = (s.rx_packets.load(Relaxed), s.concealed.load(Relaxed), s.late.load(Relaxed));
            let paths: Vec<String> = s
                .path_rx
                .iter()
                .zip(last_paths.iter_mut())
                .map(|(p, l)| {
                    let v = p.load(Relaxed);
                    let d = v - *l;
                    *l = v;
                    d.to_string()
                })
                .collect();
            let l = format!(
                "{peer}  delay {delay}  rtt {:.1} ms  buf {:.1} ms  rx {}/s  conc {}  late {}  drift {:+.1} ppm  under {}",
                s.rtt_us.load(Relaxed) as f32 / 1000.0,
                s.depth_us.load(Relaxed) as f32 / 1000.0,
                paths.join("+"),
                now.1 - last.1,
                now.2 - last.2,
                s.drift_ppb.load(Relaxed) as f32 / 1000.0,
                s.underruns.load(Relaxed),
            );
            last = now;
            l
        } else {
            match *s.remote.lock().unwrap() {
                Some(r) if link.connected() => format!(
                    "→ {}  delay {delay}  remote buf {:.1} ms  conc {}  late {}  drift {:+.1} ppm{}",
                    link.peers().iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", "),
                    r.depth_us as f32 / 1000.0,
                    r.concealed,
                    r.late,
                    r.drift_ppb as f32 / 1000.0,
                    if r.flags & 2 != 0 { "  SILENT" } else { "" }
                ),
                _ => "waiting for a receiver…".to_string(),
            }
        };
        eprint!("\r{line}     ");
    }
}

fn fmt_ms(ms: f32) -> String {
    format!("{ms:.1} ms")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn parses_stl_receiver_with_two_paths() {
        let c = parse(args(
            "--receive --stl --key abc --peer 192.0.2.1 --via 127.0.0.1 --via ::1 --clock locked",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(c.direction, Direction::Receive);
        assert_eq!(c.peers, vec!["192.0.2.1:5004".parse().unwrap()]);
        assert_eq!(c.vias.len(), 2);
        assert_eq!(c.key.as_deref(), Some("abc"));
        assert_eq!(c.clock, ClockMode::Locked);
        assert_eq!((c.frame_ms, c.jitter_ms, c.redundancy), (5.0, 20.0, 1));
    }

    #[test]
    fn pcm_defaults_to_no_redundancy() {
        let c = parse(args("--codec pcm")).unwrap().unwrap();
        assert_eq!(c.redundancy, 0);
        let c = parse(args("--codec pcm -r 1")).unwrap().unwrap();
        assert_eq!(c.redundancy, 1);
    }
}
