fn main() {
    // Central migrations compile into the binary: rebuild when one is added.
    println!("cargo::rerun-if-changed=database/migrations");
}
