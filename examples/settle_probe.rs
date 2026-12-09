//! WRITES TO THE NT. Measures what the NT shows while it loads a preset:
//! loads the given preset, appends it to an empty preset, then loads it again,
//! printing each change of slot count and preset name. Unsaved changes are
//! lost.
//!
//! cargo run --release --example settle_probe -- "/presets/Name.json"

use midir::{Ignore, MidiInput, MidiOutput};
use nt_bridge::codec::{self, Framer, MidiMessage};
use nt_bridge::platform;
use std::sync::mpsc;
use std::time::{Duration, Instant};

struct Nt {
    out: midir::MidiOutputConnection,
    rx: mpsc::Receiver<Vec<u8>>,
    framer: Framer,
}

impl Nt {
    fn send(&mut self, cmd: u8, p: &[u8]) {
        while self.rx.try_recv().is_ok() {}
        self.out.send(&codec::build(0, cmd, p)).unwrap();
    }

    /// The first reply to `cmd` within `ms`, and when it came.
    fn ask(&mut self, cmd: u8, p: &[u8], reply: u8, ms: u64) -> Option<(Duration, Vec<u8>)> {
        self.send(cmd, p);
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(ms);
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            let bytes = self.rx.recv_timeout(left).ok()?;
            let (mut msgs, mut d) = (vec![], vec![]);
            self.framer.push(&bytes, &mut msgs, &mut d);
            for m in msgs {
                if let MidiMessage::Sysex(s) = m
                    && let Some(f) = codec::parse(&s)
                    && f.cmd == reply
                {
                    return Some((t0.elapsed(), f.payload.to_vec()));
                }
            }
        }
        None
    }

    fn count(&mut self) -> Option<(Duration, u8)> {
        self.ask(0x60, &[], 0x60, 1000)
            .map(|(t, p)| (t, p.first().copied().unwrap_or(255)))
    }
}

fn main() -> anyhow::Result<()> {
    let nt = platform::list()
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("no NT found"))?;
    let mut mi = MidiInput::new("nt-bridge-probe")?;
    mi.ignore(Ignore::None);
    let ip = mi.find_port_by_id(&nt.input_id).unwrap();
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let _in = mi
        .connect(&ip, "in", move |_, b, _| drop(tx.send(b.to_vec())), ())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let mo = MidiOutput::new("nt-bridge-probe")?;
    let op = mo.find_port_by_id(&nt.output_id).unwrap();
    let out = mo.connect(&op, "out").map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut nt = Nt {
        out,
        rx,
        framer: Framer::default(),
    };

    let path = std::env::args()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("give a preset path"))?;
    let load = |nt: &mut Nt, append: bool, what: &str| {
        let mut p = vec![u8::from(append)];
        p.extend(path.as_bytes());
        p.push(0);
        nt.send(0x34, &p);
        let t0 = Instant::now();
        let mut last = None;
        println!("-- {what}");
        while t0.elapsed() < Duration::from_millis(4000) {
            let c = nt.count().map(|c| c.1);
            let n = nt.ask(0x41, &[], 0x41, 1000).map(|(_, p)| {
                String::from_utf8_lossy(&p)
                    .trim_end_matches(['\0', ' '])
                    .to_string()
            });
            let now = (c, n);
            if Some(&now) != last.as_ref() {
                println!(
                    "{:>7.1} ms: count {:?} name {:?}",
                    t0.elapsed().as_secs_f64() * 1e3,
                    now.0,
                    now.1
                );
                last = Some(now);
            }
        }
    };
    load(&mut nt, false, "load");
    nt.send(0x35, &[]);
    std::thread::sleep(Duration::from_millis(500));
    println!("after new preset: {:?}", nt.count());
    load(&mut nt, true, "append to an empty preset");
    load(&mut nt, false, "load again");
    Ok(())
}
