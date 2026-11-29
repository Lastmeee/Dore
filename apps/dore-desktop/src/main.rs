#![forbid(unsafe_code)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Dore Desktop application entry point (Dioxus 0.7 Desktop).

pub mod components;
pub mod state;
pub mod views;

use dioxus::prelude::*;

const MAIN_CSS: Asset = asset!("/assets/main.css");

fn main() {
    dioxus::launch(App);
}

#[component]
fn App() -> Element {
    rsx! {
        document::Stylesheet { href: MAIN_CSS }
        main {
            h1 { "Dore" }
        }
    }
}
