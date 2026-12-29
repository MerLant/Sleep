//! The sound of programs through PipeWire. Our stream is linked to those of the
//! programs, beside the speakers, also to those that are opened later. PipeWire
//! mixes them.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc;
use std::thread::JoinHandle;

use pipewire as pw;
use pw::client::{Client, ClientListener};
use pw::context::ContextRc;
use pw::core::{CoreRc, PW_ID_CORE};
use pw::link::Link;
use pw::main_loop::MainLoopRc;
use pw::properties::properties;
use pw::registry::{GlobalObject, Listener, RegistryRc};
use pw::spa;
use pw::spa::utils::dict::DictRef;
use pw::stream::{StreamFlags, StreamRc};
use pw::types::ObjectType;
use sleep_plugin::SAMPLE_RATE;
use sleep_plugin::sound::{App, Listen, Sink};

fn text(e: impl std::fmt::Display) -> String {
    format!("PipeWire: {e}")
}

// ---- what there is ----

/// A process that is connected to PipeWire.
#[derive(Debug, Default, Clone)]
struct Program {
    id: Option<u32>,
    name: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct Port {
    node: u32,
    channel: String,
    output: bool,
}

/// Whether it is this client, or another one that runs beside it: that one plays
/// the voices of a channel, too.
fn is_us(pid: u32) -> bool {
    let executable = |pid: &str| Some(std::fs::read_link(format!("/proc/{pid}/exe")).ok()?.file_name()?.to_owned());
    pid == std::process::id() || executable(&pid.to_string()).is_some_and(|name| Some(name) == executable("self"))
}

/// What we know about streams and their ports, by the number of the object.
#[derive(Default)]
struct Graph {
    /// Only those that have introduced themselves.
    programs: HashMap<u32, Program>,
    /// Streams to the speakers, with the program each belongs to.
    players: HashMap<u32, u32>,
    ports: HashMap<u32, Port>,
}

impl Graph {
    /// Name of the program that plays this stream. `None` for our own, and while it
    /// is not known whose it is.
    fn name(&self, player: u32) -> Option<&str> {
        let program = self.programs.get(self.players.get(&player)?)?;
        if program.id.is_some_and(is_us) {
            return None;
        }
        let name = program.name.as_deref().unwrap_or("Без названия");
        // Programs that use ALSA are introduced by a part of PipeWire.
        Some(name.strip_prefix("PipeWire ALSA [").and_then(|n| n.strip_suffix(']')).unwrap_or(name))
    }

    fn apps(&self) -> Vec<App> {
        let names = self.players.keys().filter_map(|p| self.name(*p));
        let mut list: Vec<_> = names.map(|n| App { id: n.into(), name: n.into() }).collect();
        list.sort_by_cached_key(|a| (a.name.to_lowercase(), a.name.clone()));
        list.dedup();
        list
    }

    /// Pairs of ports that `ours` needs to hear all this.
    fn wanted(&self, listen: &Listen, ours: u32) -> Vec<(u32, u32)> {
        let is_wanted = |name: &str| match listen {
            Listen::Everything => true,
            Listen::Apps(names) => names.iter().any(|n| n == name),
        };
        let inputs: Vec<_> = self.ports.iter().filter(|(_, p)| p.node == ours && !p.output).collect();
        let outputs = self.ports.iter().filter(|(_, p)| p.output && self.name(p.node).is_some_and(is_wanted));
        outputs
            .flat_map(|(from, output)| {
                let fits = |input: &str| side(&output.channel).is_none_or(|side| side == input);
                inputs.iter().filter(move |(_, i)| fits(&i.channel)).map(|(to, _)| (*from, **to))
            })
            .collect()
    }
}

/// `FL` or `FR`; `None` for both, such as a mono or a centre channel.
fn side(channel: &str) -> Option<&'static str> {
    match channel {
        "FL" | "SL" | "RL" | "FLC" | "TFL" | "TRL" => Some("FL"),
        "FR" | "SR" | "RR" | "FRC" | "TFR" | "TRR" => Some("FR"),
        _ => None,
    }
}

/// Follows what happens in PipeWire. Fields are dropped in this order.
struct Watcher {
    _listener: Listener,
    _clients: Rc<RefCell<HashMap<u32, (ClientListener, Client)>>>,
}

fn number(props: &DictRef, key: &str) -> Option<u32> {
    props.get(key)?.parse().ok()
}

fn watch(registry: &RegistryRc, graph: &Rc<RefCell<Graph>>, changed: impl Fn() + 'static) -> Watcher {
    let clients = Rc::new(RefCell::new(HashMap::new()));
    let changed = Rc::new(changed);
    let added = {
        let (registry, graph, clients, changed) =
            (registry.downgrade(), graph.clone(), clients.clone(), changed.clone());
        move |object: &GlobalObject<&DictRef>| {
            let Some(props) = object.props else { return };
            match object.type_ {
                ObjectType::Client => {
                    // Only the object itself tells the number of its process.
                    let Some(client) = registry.upgrade().and_then(|r| r.bind::<Client, _>(object).ok()) else {
                        return;
                    };
                    let (graph, changed, id) = (graph.clone(), changed.clone(), object.id);
                    let introduced = move |info: &pw::client::ClientInfoRef| {
                        let Some(props) = info.props() else { return };
                        let name = props.get("application.name").or_else(|| props.get("application.process.binary"));
                        let program =
                            Program { id: number(props, "application.process.id"), name: name.map(str::to_owned) };
                        graph.borrow_mut().programs.insert(id, program);
                        changed();
                    };
                    let listener = client.add_listener_local().info(introduced).register();
                    clients.borrow_mut().insert(object.id, (listener, client));
                }
                ObjectType::Node if props.get("media.class") == Some("Stream/Output/Audio") => {
                    if let Some(client) = number(props, "client.id") {
                        graph.borrow_mut().players.insert(object.id, client);
                    }
                }
                ObjectType::Port => {
                    let Some(node) = number(props, "node.id") else { return };
                    let channel = props.get("audio.channel").unwrap_or_default().to_owned();
                    let output = props.get("port.direction") == Some("out");
                    graph.borrow_mut().ports.insert(object.id, Port { node, channel, output });
                }
                _ => return,
            }
            changed();
        }
    };
    let (graph, gone) = (graph.clone(), clients.clone());
    let removed = move |id| {
        {
            let mut graph = graph.borrow_mut();
            graph.programs.remove(&id);
            graph.players.remove(&id);
            graph.ports.remove(&id);
        }
        // Not while it is borrowed: dropping calls PipeWire.
        let client = gone.borrow_mut().remove(&id);
        drop(client);
        changed();
    };
    let listener = registry.add_listener_local().global(added).global_remove(removed).register();
    Watcher { _listener: listener, _clients: clients }
}

fn connect() -> Result<(MainLoopRc, CoreRc), String> {
    pw::init();
    let main_loop = MainLoopRc::new(None).map_err(text)?;
    let context = ContextRc::new(&main_loop, None).map_err(text)?;
    let core = context.connect_rc(None).map_err(text)?;
    Ok((main_loop, core))
}

/// Waits until PipeWire has answered everything so far.
fn round_trip(main_loop: &MainLoopRc, core: &CoreRc) -> Result<(), String> {
    let pending = core.sync(0).map_err(text)?;
    let result = Rc::new(RefCell::new(None));
    let (done, failed) = ((main_loop.clone(), result.clone()), (main_loop.clone(), result.clone()));
    let _listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == PW_ID_CORE && seq == pending {
                *done.1.borrow_mut() = Some(Ok(()));
                done.0.quit();
            }
        })
        .error(move |id, _, _, message| {
            if id == PW_ID_CORE {
                *failed.1.borrow_mut() = Some(Err(text(message)));
                failed.0.quit();
            }
        })
        .register();
    loop {
        main_loop.run();
        if let Some(result) = result.borrow_mut().take() {
            return result;
        }
    }
}

pub fn apps() -> Result<Vec<App>, String> {
    let (main_loop, core) = connect()?;
    let registry = core.get_registry_rc().map_err(text)?;
    let graph = Rc::default();
    let _watcher = watch(&registry, &graph, || {});
    // First the objects, then what programs say about themselves.
    round_trip(&main_loop, &core)?;
    round_trip(&main_loop, &core)?;
    let apps = graph.borrow().apps();
    Ok(apps)
}

// ---- capturing ----

struct Stop;

struct Capture {
    stop: pw::channel::Sender<Stop>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.stop.send(Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub fn start(listen: Listen, sink: Sink) -> Result<Box<dyn Any + Send>, String> {
    let (stop, stopped) = pw::channel::channel();
    let (tx, started) = mpsc::channel();
    let thread = std::thread::Builder::new().name("sound".into()).spawn(move || {
        let ready = || drop(tx.send(Ok(())));
        if let Err(e) = run(listen, &sink, stopped, ready) {
            // One of the two is heard, depending on whether it has started.
            let _ = tx.send(Err(e.clone()));
            sink.ended(&e);
        }
    });
    let capture = Capture { stop, thread: Some(thread.map_err(|e| e.to_string())?) };
    started.recv().map_err(|_| "паника в плагине".to_owned())??;
    Ok(Box::new(capture))
}

/// 32-bit floats, left and right in turn.
fn format() -> Result<Vec<u8>, String> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(SAMPLE_RATE);
    info.set_channels(2);
    let mut position = info.position();
    position[..2].copy_from_slice(&[spa::sys::SPA_AUDIO_CHANNEL_FL, spa::sys::SPA_AUDIO_CHANNEL_FR]);
    info.set_position(position);
    let object = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    let bytes = std::io::Cursor::new(vec![]);
    let written = spa::pod::serialize::PodSerializer::serialize(bytes, &spa::pod::Value::Object(object));
    Ok(written.map_err(|e| text(format!("{e:?}")))?.0.into_inner())
}

fn receive(stream: &pw::stream::Stream, sink: &Sink) {
    let Some(mut buffer) = stream.dequeue_buffer() else { return };
    let Some(data) = buffer.datas_mut().first_mut() else { return };
    let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
    let Some(bytes) = data.data().and_then(|d| d.get(offset..offset + size)) else { return };
    sink.samples(bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect());
}

/// Returns once it is stopped, or with the reason why it is over.
fn run(listen: Listen, sink: &Sink, stopped: pw::channel::Receiver<Stop>, ready: impl FnOnce()) -> Result<(), String> {
    let (main_loop, core) = connect()?;
    let quit = main_loop.clone();
    let _stopped = stopped.attach(main_loop.loop_(), move |Stop| quit.quit());

    let failure = Rc::new(RefCell::new(None));
    let (quit, reason) = (main_loop.clone(), failure.clone());
    let _errors = core
        .add_listener_local()
        .error(move |id, _, _, message| {
            // Others are about a link whose port has gone in the meantime.
            if id == PW_ID_CORE {
                *reason.borrow_mut() = Some(text(message));
                quit.quit();
            }
        })
        .register();

    let properties = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
        // The links are our business, not that of the session manager.
        *pw::keys::NODE_AUTOCONNECT => "false",
    };
    let stream = StreamRc::new(core.clone(), "Sleep", properties).map_err(text)?;
    let to = sink.clone();
    let _samples = stream
        .add_local_listener_with_user_data(())
        .process(move |stream, ()| receive(stream, &to))
        .register()
        .map_err(text)?;
    let format = format()?;
    let mut params = [spa::pod::Pod::from_bytes(&format).ok_or("PipeWire: формат звука")?];
    // Without `RT_PROCESS`: the client encodes the samples right in the callback.
    stream.connect(spa::utils::Direction::Input, None, StreamFlags::MAP_BUFFERS, &mut params).map_err(text)?;

    let registry = core.get_registry_rc().map_err(text)?;
    let graph = Rc::new(RefCell::new(Graph::default()));
    // They last as long as we hold them.
    let links: RefCell<HashMap<(u32, u32), Link>> = RefCell::default();
    let update = {
        let (graph, core, stream, busy) = (graph.clone(), core.clone(), stream.clone(), Cell::new(false));
        move || {
            if busy.replace(true) {
                return;
            }
            let wanted = graph.borrow().wanted(&listen, stream.node_id());
            let mut links = links.borrow_mut();
            links.retain(|ports, _| wanted.contains(ports));
            for ports in wanted {
                if links.contains_key(&ports) {
                    continue;
                }
                let properties = properties! {
                    "link.output.port" => ports.0.to_string(),
                    "link.input.port" => ports.1.to_string(),
                };
                match core.create_object::<Link>("link-factory", &properties) {
                    Ok(link) => drop(links.insert(ports, link)),
                    Err(e) => eprintln!("sound: {}", text(e)),
                }
            }
            busy.set(false);
        }
    };
    let _watcher = watch(&registry, &graph, update);
    ready();
    main_loop.run();
    failure.take().map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(node: u32, channel: &str, output: bool) -> Port {
        Port { node, channel: channel.into(), output }
    }

    #[test]
    fn programs_are_linked_side_by_side_and_never_ourselves() {
        let mut graph = Graph::default();
        let program = |id, name: &str| Program { id, name: Some(name.into()) };
        graph.programs.insert(1, program(Some(std::process::id()), "Sleep"));
        graph.programs.insert(2, program(Some(0), "PipeWire ALSA [mpv]"));
        graph.programs.insert(3, program(None, "Firefox"));
        // The program of the last stream has not introduced itself yet.
        graph.players.extend([(10, 1), (20, 2), (30, 3), (40, 4)]);
        for (node, channels) in [(10, ["FL", "FR"]), (20, ["FL", "FR"]), (30, ["MONO", ""]), (40, ["FL", "FR"])] {
            for (n, channel) in (0..).zip(channels).filter(|(_, c)| !c.is_empty()) {
                graph.ports.insert(node + 1 + n, port(node, channel, true));
            }
        }
        graph.ports.extend([(51, port(50, "FL", false)), (52, port(50, "FR", false))]);
        // An input of somebody else.
        graph.ports.insert(61, port(60, "FL", false));

        assert_eq!(graph.apps().iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["Firefox", "mpv"]);
        let wanted = |listen| {
            let mut wanted = graph.wanted(&listen, 50);
            wanted.sort_unstable();
            wanted
        };
        assert_eq!(wanted(Listen::Apps(vec!["mpv".into()])), [(21, 51), (22, 52)]);
        assert_eq!(wanted(Listen::Everything), [(21, 51), (22, 52), (31, 51), (31, 52)]);
        assert!(wanted(Listen::Apps(vec!["Sleep".into()])).is_empty());
    }
}
