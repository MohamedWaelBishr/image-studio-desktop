//! Image Studio desktop app entry point.

// No console window next to the app on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // Must come first: when this executable is started as the PDF worker it
    // extracts the text and exits here.
    studio_media::pdf_worker_entry();
    image_studio_lib::run();
}
