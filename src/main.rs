#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod agent;
mod events;
mod http;
mod model;
mod panels;
use litelist::reminders;
mod render;
mod storage;
mod ui;
mod workflow;
mod writer;

fn main() {
    if let Err(error) = ui::run() {
        ui::error_box(&format!("LiteList 无法启动：\n{error}"));
        std::process::exit(1);
    }
}
