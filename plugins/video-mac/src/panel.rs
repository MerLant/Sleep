//! What the user can set: the usual, and what only this plugin has.

use sleep_plugin::Control;
use sleep_plugin::panel::{self, Basics, Input, Item, Offer, RATES, SIZES, Section, Values};
use sleep_plugin::video::Request;

const CURSOR: &str = "cursor";

/// It is, unless the user does not want that.
pub fn shows_cursor(values: &Values) -> bool {
    values.get(CURSOR).is_none_or(|v| v != "off")
}

struct Panel {
    basics: Basics,
    cursor: bool,
}

pub fn open(values: &Values) -> Result<Box<dyn panel::Panel>, String> {
    let offer = Offer { sources: crate::capture::sources, sound: crate::SOUND, sizes: SIZES, rates: RATES };
    Ok(Box::new(Panel { basics: Basics::open(offer, values), cursor: shows_cursor(values) }))
}

impl Panel {
    fn add_to(&self, values: &mut Values) {
        values.insert(CURSOR.into(), if self.cursor { "on" } else { "off" }.into());
    }
}

impl panel::Panel for Panel {
    fn view(&self) -> Vec<Section> {
        let mut view = self.basics.view();
        let cursor = Item::Param {
            id: CURSOR.into(),
            name: "Показывать курсор".into(),
            value: f32::from(self.cursor),
            control: Control::Switch,
        };
        view.push(Section { title: "Дополнительно".into(), items: vec![cursor] });
        view
    }

    fn input(&mut self, id: &str, input: Input) {
        match (id, input) {
            (CURSOR, Input::Value(value)) => self.cursor = value != 0.0,
            _ => self.basics.input(id, input),
        }
    }

    fn request(&self) -> Option<Request> {
        let mut request = self.basics.request()?;
        self.add_to(&mut request.options);
        Some(request)
    }

    fn values(&self) -> Values {
        let mut values = self.basics.values();
        self.add_to(&mut values);
        values
    }
}
