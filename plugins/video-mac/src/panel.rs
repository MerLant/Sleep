//! What the user can set: the usual, and what only this plugin has.

use sleep_plugin::panel::{self, Values};
use sleep_plugin::sound::Sounds;
use sleep_plugin::ui::{Input, View, param, section};
use sleep_plugin::video::Request;
use sleep_plugin::{Control, Param};
use sleep_plugin_kit::panel::{Basics, Offer, RATES, SIZES};

const CURSOR: &str = "cursor";
const SHOW_CURSOR: Param =
    Param { id: CURSOR, name: "Показывать курсор", initial: 1.0, control: Control::Switch };

/// It is, unless the user does not want that.
pub fn shows_cursor(values: &Values) -> bool {
    values.get(CURSOR).is_none_or(|v| v != "off")
}

struct Panel {
    basics: Basics,
    cursor: bool,
}

pub fn open(values: &Values, shown: Option<&Request>) -> Result<Box<dyn panel::Panel>, String> {
    let offer = Offer { sources: crate::capture::sources, sound: crate::SOUND, sizes: SIZES, rates: RATES };
    Ok(Box::new(Panel {
        basics: Basics::open(offer, values, shown),
        cursor: shows_cursor(shown.map_or(values, |s| &s.options)),
    }))
}

impl Panel {
    fn add_to(&self, values: &mut Values) {
        values.insert(CURSOR.into(), if self.cursor { "on" } else { "off" }.into());
    }
}

impl panel::Panel for Panel {
    fn view(&self) -> Vec<View> {
        let mut view = self.basics.view();
        view.push(section("Дополнительно", [param(&SHOW_CURSOR, f32::from(self.cursor))]));
        view
    }

    fn input(&mut self, id: &str, input: Input) {
        match input {
            Input::Value(value) if id == CURSOR => self.cursor = value != 0.0,
            input => self.basics.input(id, input),
        }
    }

    fn request(&self) -> Option<Request> {
        let mut request = self.basics.request()?;
        self.add_to(&mut request.options);
        Some(request)
    }

    fn sounds(&self) -> Sounds {
        self.basics.sounds()
    }

    fn values(&self) -> Values {
        let mut values = self.basics.values();
        self.add_to(&mut values);
        values
    }
}
