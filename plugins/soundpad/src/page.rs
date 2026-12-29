//! What the user sees: a button beside those of the room, and a page with a button
//! for every sound.

use std::path::PathBuf;

use sleep_plugin::ui::{
    self, Align, App, Client, Color, Input, Look, Part, Region, Setup, View, button, column, icon_button, note, param,
    row, text, wrap,
};

use crate::{ID, Message, PARAMS, clip, files};

const PAGE: &str = "sounds";

pub struct Page {
    client: Client,
    folder: PathBuf,
    files: Vec<String>,
    /// First click on a sound's bin; the second one deletes.
    removing: Option<String>,
}

pub fn open(setup: Setup) -> Result<Box<dyn ui::Ui>, String> {
    Ok(Box::new(Page { client: setup.client, folder: setup.data, files: vec![], removing: None }))
}

impl Page {
    fn sound(&self, file: &str, playable: bool) -> View {
        let label = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
        let sure = self.removing.as_deref() == Some(file);
        let bin = icon_button(format!("remove:{file}"), "trash", if sure { "Точно удалить?" } else { "Удалить" })
            .small()
            .look(if sure { Look::Danger } else { Look::Plain });
        row([button(format!("play:{file}"), label).enabled(playable), bin]).gap(4.0)
    }

    fn page(&self, app: &App) -> View {
        let node = app.node(ID);
        let hint = if app.room.is_none() || !app.connected {
            Some("Зайдите в голосовой канал, чтобы включать звуки")
        } else if node.is_none_or(|n| !n.on) {
            Some("Узел выключен в настройках")
        } else if app.muted || app.deafened {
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
            Ok(clip) => self.client.message(ID, Message::Play(clip)),
            // Put into the folder by hand, or damaged since.
            Err(e) => self.client.notify(format!("{file}: {e}")),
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
            self.client.notify(failed.join("\n"));
        }
        self.files = files::list(&self.folder);
    }

    fn remove(&mut self, file: &str) {
        if self.removing.take().as_deref() != Some(file) {
            return self.removing = Some(file.to_owned());
        }
        if let Err(e) = std::fs::remove_file(self.folder.join(file)) {
            self.client.notify(format!("{file}: {e}"));
        }
        self.files = files::list(&self.folder);
    }
}

impl ui::Ui for Page {
    fn view(&mut self, app: &App) -> Vec<Part> {
        let open = app.page.as_deref() == Some(PAGE);
        let mut parts = vec![Part::page(PAGE, "Саундпад", self.page(app))];
        if app.node(ID).is_some_and(|n| n.on) {
            parts.push(Part::after(Region::Switches, icon_button("open", "music", "Саундпад").chosen(open)));
        }
        parts
    }

    fn input(&mut self, id: &str, input: Input, app: &App) {
        match (id.split_once(':').unwrap_or((id, "")), input) {
            (("open", _), _) if app.page.is_some() => self.client.close(),
            (("open", _), _) => {
                self.removing = None;
                self.files = files::list(&self.folder);
                self.client.open(PAGE);
            }
            (("play", file), _) => self.play(file),
            (("remove", file), _) => self.remove(file),
            (("add", _), Input::Files(new)) => self.add(&new),
            (("add", _), _) => self.client.choose_files("add", "Добавить"),
            (("stop", _), _) => self.client.message(ID, Message::Stop),
            ((param, _), Input::Value(value)) => self.client.configure(ID, param, value),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use sleep_plugin::Track;
    use sleep_plugin::events::Listener;
    use sleep_plugin::ui::{Action, Node, What};

    use super::*;

    #[test]
    fn sounds_are_added_played_and_removed() {
        let root = std::env::temp_dir().join(format!("sleep-page-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("Гонг.wav");
        std::fs::write(&file, clip::tests::wav(48_000, 1, 0.1)).unwrap();
        let (tx, actions) = mpsc::channel();
        let listener = Listener::new(move |a| drop(tx.send(a)));
        let client = Client::new(listener.events());
        let mut page = open(Setup { directory: root.clone(), data: root.join("data"), client }).unwrap();

        let node = |on| Node { id: ID.into(), track: Track::Microphone, on, values: [("volume".into(), 70.0)].into() };
        let mut app = App { room: Some(1), connected: true, nodes: vec![node(true)], ..App::default() };
        page.input("open", Input::Click, &app);
        assert!(matches!(actions.try_recv(), Ok(Action::Open(p)) if p == PAGE));
        page.input("add", Input::Files(vec![file.clone(), root.join("Нет.wav")]), &app);
        assert!(matches!(actions.try_recv(), Ok(Action::Notify(e)) if e.contains("Нет.wav") && !e.contains("Гонг")));

        let parts = page.view(&app);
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
        page.input("play:Гонг.wav", Input::Click, &app);
        let Ok(Action::Message { node: to, message }) = actions.try_recv() else { panic!("no sound") };
        assert!(to == ID && matches!(*message.downcast().unwrap(), Message::Play(clip) if !clip.is_empty()));

        page.input("remove:Гонг.wav", Input::Click, &app);
        assert!(page.view(&app)[0].view.find(|t| t == "Гонг").is_some());
        page.input("remove:Гонг.wav", Input::Click, &app);
        assert!(page.view(&app)[0].view.find(|t| t == "Гонг").is_none());

        // Without the node there is nothing to open.
        app.nodes = vec![node(false)];
        assert_eq!(page.view(&app).len(), 1);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
