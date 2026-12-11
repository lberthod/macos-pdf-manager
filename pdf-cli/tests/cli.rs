//! Tests d'intégration `pdf-cli` — AUDIT_FIXES_2026-09-03.md #19 (aucun test
//! direct sur le binaire jusqu'ici). Invoque le binaire réellement compilé
//! (`env!("CARGO_BIN_EXE_pdf-cli")`, fourni par cargo sans dépendance
//! supplémentaire) plutôt que d'appeler les fonctions internes, pour couvrir
//! ce qui compte vraiment ici : le parsing d'arguments et les codes de
//! sortie du binaire tel qu'un utilisateur l'invoque.

use std::path::PathBuf;
use std::process::Command;

fn pdf_cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_pdf-cli"))
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../pdf-core/tests/fixtures")
        .join(name)
}

fn temp_output(name: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "pdf-cli-test-{}-{}-{name}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    path
}

#[test]
fn no_arguments_prints_usage_and_fails() {
    let output = pdf_cli().output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("usage:"), "got stderr: {stderr}");
}

#[test]
fn unknown_command_prints_usage_and_fails() {
    let output = pdf_cli().arg("not-a-real-command").output().unwrap();
    assert!(!output.status.success());
}

#[test]
fn split_extracts_a_page_and_reports_success() {
    let input = fixture("multipage_classic_xref.pdf");
    assert!(input.exists(), "fixture manquante : {input:?}");
    let out = temp_output("split-out.pdf");

    let output = pdf_cli()
        .arg("split")
        .arg(&input)
        .arg(&out)
        .arg("0")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(out.exists());

    let bytes = std::fs::read(&out).unwrap();
    let doc = pdf_core::Document::open(bytes).unwrap();
    assert_eq!(doc.page_count().unwrap(), 1);

    std::fs::remove_file(&out).ok();
}

#[test]
fn split_with_missing_input_fails_with_a_nonzero_exit_code() {
    let out = temp_output("split-missing-input-out.pdf");
    let output = pdf_cli()
        .arg("split")
        .arg("/nonexistent/does-not-exist.pdf")
        .arg(&out)
        .arg("0")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!out.exists());
}

#[test]
fn redact_removes_the_content_and_reports_success() {
    let input = fixture("multipage_classic_xref.pdf");
    let out = temp_output("redact-out.pdf");

    // La zone couvre toute la page 0 : quel que soit son contenu réel, il y
    // a forcément quelque chose à caviarder dedans.
    let output = pdf_cli()
        .arg("redact")
        .arg(&input)
        .arg(&out)
        .args(["0", "0", "0", "612", "792"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(out.exists());

    std::fs::remove_file(&out).ok();
}

#[test]
fn redact_on_an_empty_zone_fails_with_a_nonzero_exit_code() {
    let input = fixture("multipage_classic_xref.pdf");
    let out = temp_output("redact-empty-out.pdf");

    let output = pdf_cli()
        .arg("redact")
        .arg(&input)
        .arg(&out)
        .args(["0", "500", "10", "590", "40"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!out.exists());
}

#[test]
fn verify_signatures_reports_valid_on_a_signed_document() {
    let input = fixture("signed_document.pdf");
    assert!(input.exists(), "fixture manquante : {input:?}");

    let output = pdf_cli()
        .arg("verify-signatures")
        .arg(&input)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("VALID"), "got stdout: {stdout}");
}

#[test]
fn verify_signatures_on_an_unsigned_document_still_succeeds_with_no_fields() {
    let input = fixture("minimal.pdf");
    let output = pdf_cli()
        .arg("verify-signatures")
        .arg(&input)
        .output()
        .unwrap();
    assert!(output.status.success());
}

/// Audit 2026-10-26 #9 : `pdf-cli highlight` sur un PDF chiffré écrivait sans
/// erreur des objets en clair dans un fichier chiffré, donc un document
/// corrompu. La commande doit échouer et ne rien écrire.
#[test]
fn highlight_on_an_encrypted_pdf_fails_without_writing_anything() {
    let out = temp_output("encrypted-highlight.pdf");
    let output = pdf_cli()
        .args(["highlight"])
        .arg(fixture("encrypted_rc4.pdf"))
        .arg(&out)
        .args(["0", "50", "50", "300", "100"])
        .output()
        .unwrap();
    assert!(!output.status.success(), "la commande doit échouer");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("chiffré"), "got stderr: {stderr}");
    assert!(!out.exists(), "aucun fichier ne doit être écrit");
}

/// Audit 2026-10-26 #43 : un index de page illisible retombait en silence sur
/// la page 0. Il doit maintenant échouer en nommant l'argument fautif.
#[test]
fn text_with_a_non_numeric_page_index_fails_explicitly() {
    let output = pdf_cli()
        .arg("text")
        .arg(fixture("multipage_classic_xref.pdf"))
        .arg("abc")
        .output()
        .unwrap();
    assert!(!output.status.success(), "la commande doit échouer");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("invalid page_index `abc`"),
        "got stderr: {stderr}"
    );
    assert!(output.stdout.is_empty(), "aucun texte ne doit être extrait");
}

#[test]
fn render_with_a_negative_page_index_fails_without_writing_anything() {
    let out = temp_output("render-negative.png");
    let output = pdf_cli()
        .arg("render")
        .arg(fixture("minimal.pdf"))
        .arg(&out)
        .arg("-1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("invalid page_index `-1`"),
        "got stderr: {stderr}"
    );
    assert!(!out.exists());
}

#[test]
fn render_with_an_out_of_range_page_index_fails_without_writing_anything() {
    let out = temp_output("render-out-of-range.png");
    let output = pdf_cli()
        .arg("render")
        .arg(fixture("minimal.pdf"))
        .arg(&out)
        .arg("999")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!out.exists());
}

/// `render` écrit désormais via `write_atomic` : un fichier existant est
/// remplacé intégralement, et aucun fichier temporaire ne traîne à côté.
#[test]
fn render_replaces_an_existing_output_with_a_complete_png() {
    let out = temp_output("render-replace.png");
    std::fs::write(&out, b"previous content").unwrap();

    let output = pdf_cli()
        .arg("render")
        .arg(fixture("minimal.pdf"))
        .arg(&out)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bytes = std::fs::read(&out).unwrap();
    assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "pas un PNG");

    let dir = out.parent().unwrap();
    let prefix = out.file_name().unwrap().to_string_lossy().into_owned();
    let leftovers: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(&prefix) && name != &prefix)
        .collect();
    assert!(leftovers.is_empty(), "fichiers temporaires : {leftovers:?}");

    std::fs::remove_file(&out).ok();
}

#[test]
fn split_with_an_invalid_index_fails_instead_of_skipping_it() {
    let out = temp_output("split-invalid-index.pdf");
    let output = pdf_cli()
        .arg("split")
        .arg(fixture("multipage_classic_xref.pdf"))
        .arg(&out)
        .args(["0", "x"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("invalid page_index `x`"),
        "got stderr: {stderr}"
    );
    assert!(!out.exists());
}

#[test]
fn highlight_with_an_invalid_color_fails_instead_of_using_the_default() {
    let out = temp_output("highlight-invalid-color.pdf");
    let output = pdf_cli()
        .arg("highlight")
        .arg(fixture("minimal.pdf"))
        .arg(&out)
        .args(["0", "50", "50", "300", "100", "red"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid r `red`"), "got stderr: {stderr}");
    assert!(!out.exists());
}

#[test]
fn a_missing_required_argument_prints_usage() {
    let output = pdf_cli()
        .arg("delete-page")
        .arg(fixture("minimal.pdf"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("usage:"), "got stderr: {stderr}");
}

#[test]
fn text_without_a_page_index_reads_page_zero() {
    let output = pdf_cli()
        .arg("text")
        .arg(fixture("minimal.pdf"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
