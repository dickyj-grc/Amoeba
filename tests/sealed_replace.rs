//! Verifies that staged and replaced app secrets stay encrypted on disk
//! (`sealed::seal`) when `AMOEBA_ENCRYPTION_KEY_FILE` is active, and never
//! write plain text under `secrets/<app>/`.

use amoeba::apps::manager::{AppManager, AppManagerError};
use amoeba::apps::schema::InstallValues;
use std::collections::HashMap;
use std::io::{Cursor, Write};
use zip::ZipWriter;
use zip::write::FileOptions;

fn package_zip(manifest: &str) -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let mut zip = ZipWriter::new(Cursor::new(&mut buf));
        zip.start_file("amoeba.yaml", FileOptions::<()>::default())
            .unwrap();
        zip.write_all(manifest.as_bytes()).unwrap();
        zip.finish().unwrap();
    }
    buf
}

fn manifest(image: &str, with_upstream_auth: bool) -> String {
    let mut yaml = format!(
        "api_version: v1\n\
         name: sealed-app\n\
         version: 1.0.0\n\
         app:\n\
         \x20 type: image\n\
         \x20 image: {image}\n\
         placement:\n\
         \x20 port: 8080\n\
         permissions:\n\
         \x20 read: [admin]\n\
         schema:\n\
         \x20 secrets:\n\
         \x20   TOKEN:\n\
         \x20     required: false\n"
    );
    if with_upstream_auth {
        yaml.push_str(
            "upstream_auth:\n\
             \x20 type: custom_header\n\
             \x20 header_name: x-key\n\
             \x20 secret: TOKEN\n",
        );
    }
    yaml
}

#[tokio::test]
async fn staged_and_replaced_secrets_stay_sealed_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let key_file = dir.path().join("elsewhere/encryption.key");
    amoeba::sealed::write_key_file(&key_file, &amoeba::sealed::new_key()).unwrap();
    // Safe: this integration test binary runs a single test in its own process.
    unsafe { std::env::set_var(amoeba::sealed::KEY_FILE_ENV, &key_file) };
    amoeba::sealed::start(dir.path()).unwrap();

    let manager = AppManager::new(dir.path().join("services.json"));
    let secret_path = dir.path().join("secrets/sealed-app/TOKEN");

    // 1. Initial install seals the secret on disk (never plaintext).
    let old_plain = "super-secret-old-value-45";
    manager
        .install(
            &package_zip(&manifest("hello-world:latest", false)),
            InstallValues {
                secrets: HashMap::from([("TOKEN".to_string(), old_plain.to_string())]),
                replace: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let raw_old = std::fs::read_to_string(&secret_path).unwrap();
    assert!(amoeba::sealed::is_sealed(&raw_old), "expected sealed value");
    assert!(!raw_old.contains(old_plain), "plaintext leaked to disk");
    assert_eq!(
        amoeba::sealed::open("sealed-app/TOKEN", &raw_old).unwrap(),
        old_plain
    );

    // 2. Replace with a new secret seals the new value and does not leak plaintext.
    let new_plain = "super-secret-new-value-45";
    manager
        .install(
            &package_zip(&manifest("example/other:1", false)),
            InstallValues {
                secrets: HashMap::from([("TOKEN".to_string(), new_plain.to_string())]),
                replace: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let raw_new = std::fs::read_to_string(&secret_path).unwrap();
    assert!(amoeba::sealed::is_sealed(&raw_new), "expected sealed value");
    assert!(!raw_new.contains(new_plain), "plaintext leaked to disk");
    assert!(!raw_new.contains(old_plain), "old plaintext leaked to disk");
    assert_eq!(
        amoeba::sealed::open("sealed-app/TOKEN", &raw_new).unwrap(),
        new_plain
    );

    // 3. Refused replace (upstream_auth without value) keeps the sealed secret intact.
    let refused = manager
        .install(
            &package_zip(&manifest("example/other:2", true)),
            InstallValues {
                replace: true,
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(refused, Err(AppManagerError::Validation(m)) if m.contains("TOKEN")));
    let raw_kept = std::fs::read_to_string(&secret_path).unwrap();
    assert_eq!(raw_kept, raw_new);

    // 4. Replace without the secret removes the old sealed secret file.
    manager
        .install(
            &package_zip(&manifest("example/other:2", false)),
            InstallValues {
                replace: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(!secret_path.exists(), "old secret must be removed");
}
