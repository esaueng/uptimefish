// `sqlx::migrate!` embeds the migration files at compile time. Rebuild when
// they change.
fn main() {
    println!("cargo:rerun-if-changed=migrations");
}
