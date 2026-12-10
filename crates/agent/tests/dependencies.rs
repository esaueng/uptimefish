//! The agent runs inside a customer's network, so it carries only the wire
//! types, the checker and the mesh watchers: none of the server's crates,
//! directly or through those three.

fn our_dependencies(manifest: &str) -> Vec<String> {
    let manifest: toml::Table = manifest.parse().unwrap();
    manifest["dependencies"]
        .as_table()
        .unwrap()
        .keys()
        .filter(|name| name.starts_with("uptimefish-"))
        .cloned()
        .collect()
}

#[test]
fn the_agent_depends_on_no_server_crate() {
    assert_eq!(
        our_dependencies(include_str!("../Cargo.toml")),
        ["uptimefish-checker", "uptimefish-core", "uptimefish-mesh"]
    );
    assert_eq!(
        our_dependencies(include_str!("../../mesh/Cargo.toml")),
        ["uptimefish-checker", "uptimefish-core"]
    );
    assert_eq!(
        our_dependencies(include_str!("../../checker/Cargo.toml")),
        ["uptimefish-core"]
    );
    assert!(our_dependencies(include_str!("../../core/Cargo.toml")).is_empty());
}
