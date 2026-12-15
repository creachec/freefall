fn main() {
    std::process::exit(freefall_client_core::runner::main(
        freefall_linux::CLIENT_NAME,
        freefall_linux::real_backends,
        || None,
        |_| 0,
    ));
}
