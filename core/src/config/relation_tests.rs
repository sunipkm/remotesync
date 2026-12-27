//! Tests of the relations between devices, and what they allow.

use super::*;

#[test]
fn peers_load_and_relations_order() {
    let text = r#"
            name = "studio"
            port = 47831
            download_dir = "/tmp"
            [[peers]]
            id = "ab"
            name = "bravo"
            account = 7
            [[people]]
            id = "7"
            name = "ann"
            devices = ["ab"]
        "#;
    let cfg: Config = toml::from_str(text).unwrap();
    assert_eq!(cfg.relation("ab"), Some(Relation::Device));
    assert!(cfg.is_own_device("ab"));
    assert_eq!(cfg.relation("zz"), None);
    assert_eq!(cfg.person_of("ab").unwrap().name, "ann");
    assert!(Relation::Contact < Relation::Device);
}

#[test]
fn roles_decide_which_way_files_go() {
    let text = r#"
            name = "nas"
            port = 47831
            download_dir = "/tmp"
            [account]
            server = "https://sync.example.org"
            role = "receiver"
            [[peers]]
            id = "inst"
            name = "spectrometer"
            role = "sender"
            [[peers]]
            id = "lab"
            name = "laptop"
        "#;
    let mut cfg: Config = toml::from_str(text).unwrap();
    assert_eq!(cfg.my_role(), Role::Receiver);
    assert_eq!(cfg.role_of("lab"), Role::Both, "no role: both");
    // The instrument sends here; nothing goes back to it.
    assert!(cfg.may_take_from("inst").is_ok());
    assert!(cfg.may_send_to("inst").is_err());
    // A receiver gives nothing out, even to a device that does both.
    let why = cfg.may_send_to("lab").unwrap_err().to_string();
    assert!(why.contains("does not send"), "{why}");
    assert!(cfg.may_take_from("lab").is_ok());
    // As a sender itself: only out, and never to another sender.
    if let Some(a) = cfg.account.as_mut() {
        a.role = Role::Sender;
    }
    assert!(cfg.may_send_to("lab").is_ok());
    assert!(cfg.may_send_to("inst").is_err());
    assert!(cfg.may_take_from("lab").is_err());
}

#[test]
fn a_collaborators_device_is_reached_only_where_it_lets_one_in() {
    let text = r#"
            name = "studio"
            port = 47831
            download_dir = "/tmp"
            [account]
            server = "https://s"
            login = "ann"
            id = 7
            [[peers]]
            id = "cc33cc33"
            name = "bob-desktop"
            relation = "contact"
            account = 9
            user = true
            access = { ssh = true, ports = "5432" }
            [[peers]]
            id = "dd44dd44"
            name = ""
            relation = "contact"
            account = 9
            user = true
            [[people]]
            id = "9"
            name = "bob"
            devices = ["cc33cc33", "dd44dd44"]
        "#;
    let cfg: Config = toml::from_str(text).unwrap();
    let a = cfg.collaborator_access("cc33cc33").unwrap();
    assert!(a.ssh && a.ports == "5432");
    assert_eq!(cfg.collaborator_access("dd44dd44"), None);
    assert_eq!(
        cfg.find_device("bob-desktop@bob").as_deref(),
        Some("cc33cc33")
    );
    // Unnamed: no name, not even an empty one, reaches it.
    assert_eq!(cfg.find_device("@bob"), None);
    assert_eq!(cfg.find_device("-@bob"), None);
}

#[test]
fn a_collaborators_device_is_name_at_sponsor() {
    let text = r#"
            name = "studio"
            port = 47831
            download_dir = "/tmp"
            [account]
            server = "https://s"
            login = "ann"
            id = 7
            [[peers]]
            id = "aa11aa11"
            name = "lab-nas"
            account = 7
            [[peers]]
            id = "bb22bb22"
            name = "Lab NAS"
            account = 9
            relation = "contact"
            [[peers]]
            id = "cc33cc33"
            name = "scope"
            account = 9
            relation = "contact"
            [[people]]
            id = "7"
            name = "ann"
            devices = ["aa11aa11"]
            [[people]]
            id = "9"
            name = "bob"
            devices = ["bb22bb22", "cc33cc33"]
        "#;
    let cfg: Config = toml::from_str(text).unwrap();
    // A bare name: this account's devices only.
    assert_eq!(cfg.find_device("lab-nas").as_deref(), Some("aa11aa11"));
    assert_eq!(cfg.find_device("scope"), None);
    // name@sponsor: theirs (names compared as host labels); this
    // account's with its own login.
    assert_eq!(cfg.find_device("lab-nas@bob").as_deref(), Some("bb22bb22"));
    assert_eq!(cfg.find_device("scope@Bob").as_deref(), Some("cc33cc33"));
    assert_eq!(cfg.find_device("lab-nas@ann").as_deref(), Some("aa11aa11"));
    assert_eq!(cfg.find_device("scope@carol"), None);
    // IDs, by their start.
    assert_eq!(cfg.find_device("cc33").as_deref(), Some("cc33cc33"));
    assert_eq!(crate::tunnel::device_host("Lab NAS@Bob"), "lab-nas.bob");
}
