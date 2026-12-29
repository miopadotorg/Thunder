// src/main.rs — Entry point of the Thunder file manager
fn main() {
    let code = thunder_fm::app::run();
    // Does not wait for background work that may be stuck, such as reading from a server that
    // no longer answers.
    std::process::exit(code.get().into());
}
