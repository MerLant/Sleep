//! What the user sees: a button beside those of the room, and a page with a button
//! for every sound.

use std::path::PathBuf;

use sleep_plugin::state::State;
use sleep_plugin::ui::{
    Align, Color, Input, Look, Part, Region, View, button, column, icon_button, note, param, row, text, wrap,
};
use sleep_plugin::{Client, Plugin};

use crate::{ID, Message, PARAMS, clip, files};

const PAGE: &str = "sounds";

pub struct Page {
    client: Client,
    folder: PathBuf,
    files: Vec<String>,
    /// First click on a sound's bin; the second one deletes.
    removing: Option<String>,
}

impl Page {
    pub fn new(client: Client) -> Self {
        let folder = client.data().to_owned();
        Self { client, folder, files: vec![], removing: None }
    }

    fn sound(&self, file: &str, playable: bool) -> View {
        let label = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
        let sure = self.removing.as_deref() == Some(file);
        let bin = icon_button(format!("remove:{file}"), "trash", if sure { "Точно удалить?" } else { "Удалить" })
            .small()
            .look(if sure { Look::Danger } else { Look::Plain });
        row([button(format!("play:{file}"), label).enabled(playable), bin]).gap(4.0)
    }

    fn page(&self, state: &State) -> View {
        let node = state.node(ID);
        let hint = if state.room.is_none() || !state.connected {
            Some("Зайдите в голосовой канал, чтобы включать звуки")
        } else if node.is_none_or(|n| !n.on) {
            Some("Добавьте узел «Саундпад» в настройках звука")
        } else if state.muted || state.deafened {
            Some("Микрофон выключен: звуки тоже не слышны")
        } else {
            None
        };
        let playable = hint.is_none();
        let sounds = if self.files.is_empty() {
            let types = note(format!("Подходят {}", clip::TYPES.join(", ")));
            column([text("Файлов пока нет").text_size(18.0), types]).align(Align::Center).justify(Align::Center)
        } else {
            wrap(self.files.iter().map(|f| self.sound(f, playable))).gap(12.0).padding(20.0).scroll()
        };
        let value = |id| node.and_then(|n| n.values.get(id)).copied().unwrap_or_default();
        let actions = row([
            button("add", "Добавить файлы").with_icon("plus"),
            button("stop", "Остановить всё").with_icon("square").enabled(playable),
        ]);
        let below = PARAMS.iter().map(|p| param(p, value(p.id))).chain([actions]);
        let hint = hint.map(|h| note(h).color(Color::Moon).paddings(20.0, 8.0));
        let line = row([]).height(1.0).background(Color::Line);
        column(hint.into_iter().chain([sounds.grow(), line, column(below).gap(12.0).padding(16.0)])).gap(0.0).grow()
    }

    fn play(&self, file: &str) {
        match clip::load(&self.folder.join(file)) {
            Ok(clip) => self.client.sound().message(ID, Message::Play(clip)),
            // Put into the folder by hand, or damaged since.
            Err(e) => self.client.ui().notify(format!("{file}: {e}")),
        }
    }

    fn add(&mut self, new: &[PathBuf]) {
        // One bad file must not hold up the others.
        let failed = new.iter().filter_map(|file| {
            let name = file.file_name().unwrap_or_default().to_string_lossy();
            files::add(&self.folder, file).err().map(|e| format!("{name}: {e}"))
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
        let mut parts = vec![Part::page(PAGE, "Саундпад", self.page(&state))];
        if state.node(ID).is_some_and(|n| n.on) {
            parts.push(Part::after(Region::Switches, icon_button("open", "music", "Саундпад").chosen(open)));
        }
        parts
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
            (("add", _), _) => self.client.ui().choose_files("add", "Добавить"),
            (("stop", _), _) => self.client.sound().message(ID, Message::Stop),
            ((param, _), Input::Value(value)) => self.client.sound().configure(ID, param, value),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use sleep_plugin::Action;
    use sleep_plugin::events::Listener;
    use sleep_plugin::state::Node;
    use sleep_plugin::ui::What;
    use sleep_plugin::{sound, ui};

    use super::*;

    #[test]
    fn sounds_are_added_played_and_removed() {
        let root = std::env::temp_dir().join(format!("sleep-page-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("Гонг.wav");
        std::fs::write(&file, clip::tests::wav(48_000, 1, 0.1)).unwrap();
        let (tx, actions) = mpsc::channel();
        let listener = Listener::new(move |a| drop(tx.send(a)));
        let client = Client::new(listener.events(), root.clone(), root.join("data"));
        let mut page = Page::new(client.clone());

        let node = |on| Node { id: ID.into(), on, values: [("volume".into(), 70.0)].into() };
        let show = |on| {
            let state = State { room: Some(1), connected: true, nodes: vec![node(on)], ..State::default() };
            client.set_state(state.into());
        };
        show(true);
        page.input("open", Input::Click);
        assert!(matches!(actions.try_recv(), Ok(Action::Ui(ui::Action::Open(p))) if p == PAGE));
        page.input("add", Input::Files(vec![file.clone(), root.join("Нет.wav")]));
        assert!(
            matches!(actions.try_recv(), Ok(Action::Ui(ui::Action::Notify(e))) if e.contains("Нет.wav") && !e.contains("Гонг"))
        );

        let parts = page.view();
        assert_eq!((parts.len(), parts[0].view.find(|t| t == "Гонг")), (2, Some("play:Гонг.wav")));
        let volume = |parts: &[Part]| {
            let mut found = None;
            parts[0].view.walk(&mut |v| {
                if let (Some("volume"), What::Control { value, .. }) = (v.id.as_deref(), &v.what) {
                    found = Some(*value);
                }
            });
            found
        };
        assert_eq!(volume(&parts), Some(70.0));
        page.input("play:Гонг.wav", Input::Click);
        let Ok(Action::Sound(sound::Action::Message { node: to, message })) = actions.try_recv() else {
            panic!("no sound")
        };
        assert!(to == ID && matches!(*message.downcast().unwrap(), Message::Play(clip) if !clip.is_empty()));

        page.input("remove:Гонг.wav", Input::Click);
        assert!(page.view()[0].view.find(|t| t == "Гонг").is_some());
        page.input("remove:Гонг.wav", Input::Click);
        assert!(page.view()[0].view.find(|t| t == "Гонг").is_none());

        // Without the node there is nothing to open.
        show(false);
        assert_eq!(page.view().len(), 1);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
