fn main() {
    let mut app = app_core::AppState::new();
    println!("redragon connected: {}", app.redragon_connected());
    println!("modes: {:?}", app.redragon_modes());
    println!("-> Spectrum Cycle (index 2)");
    app.redragon_set_mode(2, 50, 100);
    std::thread::sleep(std::time::Duration::from_secs(3));
    println!("-> Breathing (index 1)");
    app.redragon_set_mode(1, 50, 100);
    std::thread::sleep(std::time::Duration::from_secs(3));
    println!("-> back to static red via set_all");
    app.redragon_set_all(255, 0, 0);
}
