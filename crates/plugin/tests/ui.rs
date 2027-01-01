use std::ffi::c_void;

use sleep_plugin::ui::*;

#[test]
fn things_are_found_by_what_the_user_reads() {
    let view = column([
        text("Звук"),
        row([choice("none", "Без звука", true), icon_button("bin", "trash", "Удалить")]),
        column([icon("app-window"), text("Окно")]).id("source:1"),
    ]);
    assert_eq!(view.find(|t| t.starts_with("Без")), Some("none"));
    assert_eq!(view.find(|t| t == "Удалить"), Some("bin"));
    assert_eq!(view.find(|t| t == "Окно"), Some("source:1"));
    // It cannot be clicked.
    assert_eq!(view.find(|t| t == "Звук"), None);
}

#[test]
fn a_surface_has_a_view_or_sends_pictures() {
    let mut view = 1u8;
    let view = std::ptr::from_mut(&mut view).addr();
    let surface = Surface::new(move |_, pictures| {
        // Two rows of one pixel, with a gap after each.
        pictures.send(1, 2, 8, &[1, 2, 3, 4, 0, 0, 0, 0, 5, 6, 7, 8, 0, 0, 0, 0]);
        Ok(view as *mut c_void)
    });
    let (tx, got) = std::sync::mpsc::channel();
    let listener = sleep_plugin::events::Listener::new(move |p: Picture| drop(tx.send((p.width, p.height, p.data))));
    let pictures = Pictures::new(listener.events());
    assert!(surface.open(true, pictures.clone()).unwrap().is_some());
    assert!(surface.open(false, pictures.clone()).unwrap().is_none());
    assert_eq!(got.recv().unwrap(), (1, 2, vec![1, 2, 3, 4, 5, 6, 7, 8]));
    assert!(surface == surface.clone());

    // Cut off: stopped before anybody reads beyond the end.
    let broken = Surface::new(|_, pictures| {
        pictures.send(1, 2, 8, &[1, 2, 3]);
        Ok(std::ptr::null_mut())
    });
    assert!(broken.open(true, pictures).unwrap_err().contains("паника") && broken != surface);
}
