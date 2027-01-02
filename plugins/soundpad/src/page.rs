//! What the user sees: a button beside those of the room, and a page with a button
//! for every sound.

use std::path::PathBuf;

use sleep_audio_common::GraphClient;
use sleep_plugin::ext::Provided;
use sleep_plugin::i18n::Catalog;
use sleep_plugin::state::State;
use sleep_plugin::ui::{
    Align, Color, Input, Look, Part, Region, View, button, column, icon_button, note, param_with, row, text, wrap,
};
use sleep_plugin::{Client, Plugin};

use crate::{ID, Message, PARAMS, clip, files, tell};

const PAGE: &str = "sounds";

const MUSIC: &str = include_str!("../assets/icons/music.svg");
const SQUARE: &str = include_str!("../assets/icons/square.svg");

pub struct Page {
    client: Client,
    graph: GraphClient,
    _offered: Provided,
    folder: PathBuf,
    files: Vec<String>,
    /// First click on a sound's bin; the second one deletes.
    removing: Option<String>,
}

impl Page {
    pub fn new(client: Client, offered: Provided) -> Self {
        let folder = client.data().to_owned();
        let graph = GraphClient::connect(&client);
        Self { client, graph, _offered: offered, folder, files: vec![], removing: None }
    }

    fn sound(&self, file: &str, playable: bool, catalog: &Catalog) -> View {
        let label = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
        let sure = self.removing.as_deref() == Some(file);
        let bin = icon_button(
            format!("remove:{file}"),
            "trash",
            if sure { catalog.t("node.soundpad.delete_confirm") } else { catalog.t("node.soundpad.delete") },
        )
        .small()
        .look(if sure { Look::Danger } else { Look::Plain });
        row([button(format!("play:{file}"), label).enabled(playable), bin]).gap(4.0)
    }

    fn page(&self, state: &State) -> View {
        let catalog = &state.catalog;
        let node = self.graph.node(ID);
        let hint = if state.room.is_none() || !state.connected {
            Some(catalog.t("node.soundpad.join_voice"))
        } else if node.as_ref().is_none_or(|n| !n.on) {
            Some(catalog.t("node.soundpad.connect_node"))
        } else {
            None
        };
        let playable = hint.is_none();
        let sounds = if self.files.is_empty() {
            let types = note(catalog.tf("node.soundpad.supported", &[("types", &clip::TYPES.join(", "))]));
            column([text(catalog.t("node.soundpad.empty")).text_size(18.0), types])
                .align(Align::Center)
                .justify(Align::Center)
        } else {
            wrap(self.files.iter().map(|f| self.sound(f, playable, catalog))).gap(12.0).padding(20.0).scroll()
        };
        let value = |id| node.as_ref().and_then(|n| n.values.get(id)).copied().unwrap_or_default();
        let actions = row([
            button("add", catalog.t("node.soundpad.add_files")).with_icon("plus"),
            button("stop", catalog.t("node.soundpad.stop_all")).with_icon(SQUARE).enabled(playable),
        ]);
        let below = PARAMS.iter().map(|p| param_with(p, value(p.id), catalog)).chain([actions]);
        let hint = hint.map(|h| note(h).color(Color::Moon).paddings(20.0, 8.0));
        let line = row([]).height(1.0).background(Color::Line);
        column(hint.into_iter().chain([sounds.grow(), line, column(below).gap(12.0).padding(16.0)])).gap(0.0).grow()
    }

    fn play(&self, file: &str) {
        let catalog = self.client.state().catalog.clone();
        match clip::load(&self.folder.join(file), &catalog) {
            Ok(clip) => tell(&Message::Play(clip.into())),
            // Put into the folder by hand, or damaged since.
            Err(e) => self.client.ui().notify(format!("{file}: {e}")),
        }
    }

    fn add(&mut self, new: &[PathBuf]) {
        let catalog = self.client.state().catalog.clone();
        // One bad file must not hold up the others.
        let failed = new.iter().filter_map(|file| {
            let name = file.file_name().unwrap_or_default().to_string_lossy();
            files::add(&self.folder, file, &catalog).err().map(|e| format!("{name}: {e}"))
        });
        let failed: Vec<_> = failed.collect();
        if !failed.is_empty() {
            self.client.ui().notify(failed.join("\n"));
        }
        self.files = files::list(&self.folder);
    }

    fn remove(&mut self, file: &str) {
        if self.removing.take().as_deref() != Some(file) {
            return self.removing = Some(file.to_owned());
        }
        if let Err(e) = std::fs::remove_file(self.folder.join(file)) {
            self.client.ui().notify(format!("{file}: {e}"));
        }
        self.files = files::list(&self.folder);
    }
}

impl Plugin for Page {
    fn view(&mut self) -> Vec<Part> {
        let state = self.client.state();
        let open = state.page.as_deref() == Some(PAGE);
        let title = state.t("node.soundpad.name");
        let switch = icon_button("open", MUSIC, title).chosen(open);
        vec![Part::page(PAGE, title, self.page(&state)), Part::after(Region::Switches, switch)]
    }

    fn input(&mut self, id: &str, input: Input) {
        match (id.split_once(':').unwrap_or((id, "")), input) {
            (("open", _), _) if self.client.state().page.is_some() => self.client.ui().close(),
            (("open", _), _) => {
                self.removing = None;
                self.files = files::list(&self.folder);
                self.client.ui().open(PAGE);
            }
            (("play", file), _) => self.play(file),
            (("remove", file), _) => self.remove(file),
            (("add", _), Input::Files(new)) => self.add(&new),
            (("add", _), _) => {
                let prompt = self.client.state().t("node.soundpad.add").to_owned();
                self.client.ui().choose_files("add", prompt);
            }
            (("stop", _), _) => tell(&Message::Stop),
            ((param, _), Input::Value(value)) => self.graph.configure(ID, param, value),
            _ => {}
        }
    }
}
