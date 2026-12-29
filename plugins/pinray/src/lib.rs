//! Screen and window capture on any system, through `pinray` and CPU memory.

mod capture;

sleep_plugin::export_screen!(capture::sources, capture::start);
