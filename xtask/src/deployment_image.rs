//! Local image digest receipts and digest-pinned deployment rendering.
//!
//! These helpers turn a locally built Docker image into a receipt that records
//! the immutable image digest plus the local build inputs, and they fail closed
//! when a Kubernetes manifest would fall back to a mutable tag. Nothing here
//! pushes to a registry.

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize as _;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// Kubernetes directory scanned for image pinning violations.
const KUBERNETES_MANIFEST_DIR: &str = "infrastructure/k8s";

/// Container image references found in one Kubernetes manifest document.
struct ContainerImage {
    image: String,
    pull_policy: Option<String>,
}

/// Record a digest receipt for a locally built image.
///
/// When `manifest` is set, every container image in that rendered manifest must
/// already be digest pinned to the receipted digest.
pub(crate) fn record_image_digest(image: &str, out: &Path, manifest: Option<&Path>) -> Result<()> {
    let workspace_version = crate::workspace_package_version(&std::env::current_dir()?)?;
    let image_id = docker_field(image, "{{.Id}}")?;
    let repo_digests = docker_repo_digests(image)?;
    let digest = repo_digest_for_image(&repo_digests, image).ok_or_else(|| {
        anyhow!(
            "image {image} has no repo digest (repo digests: [{}]); rebuild with an image-store load such as `docker buildx build --load` so the store records an immutable digest",
            repo_digests.join(", ")
        )
    })?;
    let pinned_reference = format!("{}@{digest}", image_repository(image));
    let pinned_id = docker_field(&pinned_reference, "{{.Id}}").with_context(|| {
        format!("digest-pinned reference {pinned_reference} does not resolve locally")
    })?;
    if pinned_id != image_id {
        bail!(
            "digest-pinned reference {pinned_reference} resolves to {pinned_id}, expected {image_id}"
        );
    }

    let platform = docker_field(image, "{{.Os}}/{{.Architecture}}")?;
    let size_bytes = docker_field(image, "{{.Size}}")?
        .parse::<u64>()
        .map_err(|error| anyhow!("docker reported a non-numeric image size: {error}"))?;
    let created = docker_field(image, "{{.Created}}")?;
    let labels = docker_labels(image)?;
    let git_head = git_field(&["rev-parse", "HEAD"])?;
    let git_dirty = !git_field(&["status", "--porcelain"])?.is_empty();

    let receipt = serde_json::json!({
        "schema_version": "1",
        "generated_at_unix_seconds": unix_now()?,
        "workspace_version": workspace_version,
        "image_reference": image,
        "image_id": image_id,
        "repo_digests": repo_digests,
        "digest": digest,
        "digest_pinned_reference": pinned_reference,
        "platform": platform,
        "size_bytes": size_bytes,
        "created": created,
        "labels": labels,
        "git_head": git_head,
        "git_dirty": git_dirty,
        "registry_push": false,
        "notes": "Local image receipt. No registry push was performed, so this digest only identifies the image in this local image store until the release lane pushes the same bytes.",
    });

    write_json(out, &receipt)?;
    println!("image digest receipt: {}", out.display());
    println!("digest-pinned reference: {pinned_reference}");
    println!("image id: {image_id}");
    let suffix = if git_dirty { " (dirty)" } else { "" };
    println!("git: {git_head}{suffix}");

    if let Some(manifest_path) = manifest {
        let text = fs::read_to_string(manifest_path)
            .with_context(|| format!("failed to read manifest {}", manifest_path.display()))?;
        let count =
            verify_manifest_pins_text(&text, &digest, &manifest_path.display().to_string())?;
        println!(
            "manifest pinning OK: {count} container image(s) in {} are digest pinned",
            manifest_path.display()
        );
    }

    Ok(())
}

/// Render a deployment manifest with the receipted image digest pinned.
pub(crate) fn render_digest_deployment(
    source: &Path,
    receipt: &Path,
    repository: &str,
    out: &Path,
) -> Result<()> {
    if repository.trim().is_empty()
        || repository.contains('@')
        || repository.contains(char::is_whitespace)
    {
        bail!(
            "repository {repository:?} must be a registry repository without tag, digest, or whitespace"
        );
    }

    let receipt_text = fs::read_to_string(receipt)
        .with_context(|| format!("failed to read image digest receipt {}", receipt.display()))?;
    let receipt_json: Value = serde_json::from_str(&receipt_text)
        .with_context(|| format!("{} is not valid JSON", receipt.display()))?;
    let digest = receipt_json
        .get("digest")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("{} is missing a string `digest` field", receipt.display()))?;
    let image_reference = receipt_json
        .get("image_reference")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            anyhow!(
                "{} is missing a string `image_reference` field",
                receipt.display()
            )
        })?;

    let source_text = fs::read_to_string(source)
        .with_context(|| format!("failed to read source manifest {}", source.display()))?;
    let rendered = render_pinned_manifest_text(&source_text, image_reference, repository, digest)?;

    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    fs::write(out, &rendered).with_context(|| format!("failed to write {}", out.display()))?;

    let count = verify_manifest_pins_text(&rendered, digest, &out.display().to_string())?;
    println!("rendered digest-pinned manifest: {}", out.display());
    println!("pinned image: {repository}@{digest}");
    println!("container image(s) verified: {count}");
    Ok(())
}

/// Replace the sidecar image reference in `source` with a digest-pinned one.
///
/// The source line is selected by exact reference match first. When the receipt
/// comes from a local build tag that the manifest does not use, a unique
/// hl7v2 sidecar image line is pinned instead so local receipts still render.
fn render_pinned_manifest_text(
    source: &str,
    image_reference: &str,
    repository: &str,
    digest: &str,
) -> Result<String> {
    let expected = image_reference.trim();
    let lines: Vec<&str> = source.lines().collect();
    let mut exact_match = None;
    let mut exact_count = 0_usize;
    let mut sidecar_match = None;
    let mut sidecar_count = 0_usize;
    for (index, line) in lines.iter().enumerate() {
        let Some(value) = image_line_value(line) else {
            continue;
        };
        if value == expected {
            exact_count = exact_count.saturating_add(1);
            exact_match = Some(index);
        }
        if is_hl7v2_image_name(value) {
            sidecar_count = sidecar_count.saturating_add(1);
            sidecar_match = Some(index);
        }
    }

    let target_index = match (exact_count, sidecar_count) {
        (1, _) => exact_match,
        (0, 1) => sidecar_match,
        (0, 0) => bail!("no `image:` line matched {expected:?} or an hl7v2 sidecar image"),
        (0, other) => bail!(
            "ambiguous sidecar image: {other} hl7v2 image lines found; pass a receipted reference that matches one of them"
        ),
        (other, _) => bail!("expected exactly one `image: {expected}` line, found {other}"),
    };
    let Some(target_index) = target_index else {
        bail!("no `image:` line selected for {expected:?}");
    };

    let mut rendered = String::with_capacity(
        source
            .len()
            .saturating_add(digest.len())
            .saturating_add(repository.len()),
    );
    for (index, line) in lines.iter().enumerate() {
        if index == target_index {
            let trimmed = line.trim_start();
            let indent = line.strip_suffix(trimmed).unwrap_or("");
            rendered.push_str(indent);
            rendered.push_str("image: ");
            rendered.push_str(repository);
            rendered.push('@');
            rendered.push_str(digest);
            rendered.push('\n');
            continue;
        }
        rendered.push_str(line);
        rendered.push('\n');
    }
    Ok(rendered)
}

/// Value of an `image:` line, with quotes trimmed.
fn image_line_value(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let value = trimmed.strip_prefix("image:")?.trim();
    Some(value.trim_matches('"').trim_matches('\''))
}

/// Verify rendered manifest text pins every container image immutably.
fn verify_manifest_pins_text(text: &str, expected_digest: &str, label: &str) -> Result<usize> {
    let images =
        container_images_in_text(text).with_context(|| format!("{label} is not valid YAML"))?;
    if images.is_empty() {
        bail!("{label} does not declare any container images");
    }

    let mut pinned = 0_usize;
    for container in &images {
        if container.image.starts_with("${") {
            bail!(
                "{label}: image {:?} is an unrendered placeholder",
                container.image
            );
        }
        let Some(digest) = image_digest(&container.image) else {
            bail!(
                "{label}: image {:?} uses a mutable tag instead of an @sha256 digest",
                container.image
            );
        };
        if is_hl7v2_image_name(&container.image) && digest != expected_digest {
            bail!(
                "{label}: image {:?} is pinned to {digest}, expected receipted digest {expected_digest}",
                container.image
            );
        }
        pinned = pinned.saturating_add(1);
    }
    Ok(pinned)
}

/// Check Kubernetes manifests for mutable image references.
///
/// Fails closed when a `*digest*` manifest still uses a tag, when a tag-only
/// image is pulled with `imagePullPolicy: Always`, or when an image has neither
/// a tag nor a digest.
pub(crate) fn check_kubernetes_image_pins(root: &Path) -> Result<usize> {
    let dir = root.join(KUBERNETES_MANIFEST_DIR);
    let mut paths = Vec::new();
    for entry in fs::read_dir(&dir).with_context(|| format!("failed to read {}", dir.display()))? {
        let path = entry?.path();
        let is_manifest = path
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|ext| ext == "yaml" || ext == "yml");
        if path.is_file() && is_manifest {
            paths.push(path);
        }
    }
    paths.sort();

    for path in &paths {
        let relative = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let text = fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        check_kubernetes_image_pins_for_text(&relative, &text)?;
    }

    Ok(paths.len())
}

/// Text-level pinning rules shared by the file walker and unit tests.
fn check_kubernetes_image_pins_for_text(relative_path: &str, text: &str) -> Result<()> {
    let digest_required = relative_path.contains("digest");
    for container in container_images_in_text(text)
        .with_context(|| format!("{relative_path} is not valid YAML"))?
    {
        if container.image.starts_with("${") {
            // Unrendered placeholders are rejected by the placeholder rule in
            // the deployment provenance check; a digest is required at render
            // time, not in the template.
            continue;
        }
        if image_digest(&container.image).is_some() {
            continue;
        }
        if digest_required {
            bail!(
                "{relative_path}: image {:?} must be pinned to an @sha256 digest because the manifest name marks it as digest-pinned",
                container.image
            );
        }
        if container.pull_policy.as_deref() == Some("Always") {
            bail!(
                "{relative_path}: image {:?} uses a mutable tag with imagePullPolicy Always; pin an @sha256 digest instead",
                container.image
            );
        }
        if image_tag(&container.image).is_none() {
            bail!(
                "{relative_path}: image {:?} has no tag or digest",
                container.image
            );
        }
    }
    Ok(())
}

/// Collect `containers`/`initContainers` image references from a YAML stream.
fn container_images_in_text(text: &str) -> Result<Vec<ContainerImage>> {
    let mut images = Vec::new();
    for document in serde_yaml::Deserializer::from_str(text) {
        let value = serde_yaml::Value::deserialize(document)?;
        collect_container_images(&value, &mut images);
    }
    Ok(images)
}

fn collect_container_images(value: &serde_yaml::Value, images: &mut Vec<ContainerImage>) {
    match value {
        serde_yaml::Value::Mapping(map) => {
            for (key, child) in map {
                let is_container_list = key
                    .as_str()
                    .is_some_and(|name| name == "containers" || name == "initContainers");
                if is_container_list && let serde_yaml::Value::Sequence(items) = child {
                    for item in items {
                        if let Some(container) = container_image(item) {
                            images.push(container);
                        }
                    }
                }
                collect_container_images(child, images);
            }
        }
        serde_yaml::Value::Sequence(items) => {
            for item in items {
                collect_container_images(item, images);
            }
        }
        _ => {}
    }
}

fn container_image(value: &serde_yaml::Value) -> Option<ContainerImage> {
    let map = value.as_mapping()?;
    let mut image = None;
    let mut pull_policy = None;
    for (key, child) in map {
        match key.as_str() {
            Some("image") => image = child.as_str().map(str::to_string),
            Some("imagePullPolicy") => pull_policy = child.as_str().map(str::to_string),
            _ => {}
        }
    }
    image.map(|image| ContainerImage { image, pull_policy })
}

/// Pick the repo digest entry that belongs to `image`, or the first entry.
fn repo_digest_for_image(repo_digests: &[String], image: &str) -> Option<String> {
    let repository = image_repository(image);
    let mut fallback = None;
    for entry in repo_digests {
        let Some((entry_repository, digest)) = entry.rsplit_once('@') else {
            continue;
        };
        if entry_repository == repository {
            return Some(digest.to_string());
        }
        if fallback.is_none() {
            fallback = Some(digest.to_string());
        }
    }
    fallback
}

/// Repository part of an image reference, without tag or digest.
fn image_repository(image: &str) -> &str {
    let without_digest = image.split('@').next().unwrap_or(image);
    let last_segment = without_digest.rsplit('/').next().unwrap_or(without_digest);
    if last_segment.contains(':') {
        without_digest
            .rsplit_once(':')
            .map(|(repository, _)| repository)
            .unwrap_or(without_digest)
    } else {
        without_digest
    }
}

fn image_digest(image: &str) -> Option<&str> {
    image
        .split_once('@')
        .map(|(_, digest)| digest)
        .filter(|digest| digest.starts_with("sha256:"))
}

fn image_tag(image: &str) -> Option<&str> {
    let without_digest = image.split('@').next().unwrap_or(image);
    let last_segment = without_digest.rsplit('/').next().unwrap_or(without_digest);
    let (_, tag) = last_segment.rsplit_once(':')?;
    if tag.is_empty() { None } else { Some(tag) }
}

fn is_hl7v2_image_name(image: &str) -> bool {
    let repository = image_repository(image);
    let name = repository.rsplit('/').next().unwrap_or(repository);
    name == "hl7v2" || name == "hl7v2-rs" || name.starts_with("hl7v2-")
}

fn docker_field(image: &str, template: &str) -> Result<String> {
    let output = Command::new("docker")
        .args(["image", "inspect", "--format", template, image])
        .output()
        .map_err(|error| anyhow!("failed to run docker: {error}; is Docker on PATH?"))?;
    if !output.status.success() {
        bail!(
            "docker image inspect {image} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if value.is_empty() {
        bail!("docker image inspect {image} produced no value for {template}");
    }
    Ok(value)
}

fn docker_repo_digests(image: &str) -> Result<Vec<String>> {
    let raw = docker_field(image, "{{json .RepoDigests}}")?;
    let parsed: Value = serde_json::from_str(&raw)
        .with_context(|| format!("docker returned unparsable RepoDigests for {image}: {raw}"))?;
    let mut digests = Vec::new();
    for entry in parsed.as_array().into_iter().flatten() {
        if let Some(reference) = entry.as_str() {
            digests.push(reference.to_string());
        }
    }
    Ok(digests)
}

fn docker_labels(image: &str) -> Result<Value> {
    let raw = docker_field(image, "{{json .Config.Labels}}")?;
    let labels: Value = serde_json::from_str(&raw)
        .with_context(|| format!("docker returned unparsable labels for {image}: {raw}"))?;
    Ok(labels)
}

fn git_field(args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .args(args)
        .output()
        .map_err(|error| anyhow!("failed to run git: {error}"))?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn unix_now() -> Result<u64> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| anyhow!("system clock is before the UNIX epoch: {error}"))?;
    Ok(elapsed.as_secs())
}

fn write_json(path: &Path, value: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let mut rendered = serde_json::to_string_pretty(value)?;
    rendered.push('\n');
    fs::write(path, rendered).with_context(|| format!("failed to write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

    fn deployment(image: &str) -> String {
        format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: hl7v2-server\nspec:\n  template:\n    spec:\n      containers:\n      - name: hl7v2\n        image: {image}\n        imagePullPolicy: IfNotPresent\n"
        )
    }

    /// Rejection reason for a Result that must fail, or a test failure message.
    fn rejection<T>(result: Result<T>) -> String {
        match result {
            Ok(_) => "expected rejection, got success".to_string(),
            Err(error) => error.to_string(),
        }
    }

    fn expect_contains(message: &str, needle: &str) -> bool {
        message.contains(needle)
    }

    #[test]
    fn render_pinned_manifest_text_replaces_exactly_one_image() -> Result<()> {
        let source = deployment("hl7v2-rs:2.0.0");
        let rendered = render_pinned_manifest_text(
            &source,
            "hl7v2-rs:2.0.0",
            "ghcr.io/effortlessmetrics/hl7v2-rs",
            DIGEST,
        )?;
        if !rendered.contains(&format!(
            "image: ghcr.io/effortlessmetrics/hl7v2-rs@{DIGEST}"
        )) {
            bail!("rendered manifest is missing the pinned image:\n{rendered}");
        }
        if rendered.contains("hl7v2-rs:2.0.0") {
            bail!("tag-only reference survived rendering:\n{rendered}");
        }
        Ok(())
    }

    #[test]
    fn render_pinned_manifest_text_maps_local_tag_to_sidecar_line() -> Result<()> {
        let source = deployment("hl7v2-rs:2.0.0");
        let rendered = render_pinned_manifest_text(
            &source,
            "hl7v2:2.0.0-local",
            "ghcr.io/effortlessmetrics/hl7v2-rs",
            DIGEST,
        )?;
        if !rendered.contains(&format!(
            "image: ghcr.io/effortlessmetrics/hl7v2-rs@{DIGEST}"
        )) {
            bail!("local receipt did not pin the sidecar line:\n{rendered}");
        }
        Ok(())
    }

    #[test]
    fn render_pinned_manifest_text_requires_the_source_image() -> Result<()> {
        let source = deployment("other:1.0.0");
        match render_pinned_manifest_text(&source, "hl7v2-rs:2.0.0", "repo/name", DIGEST) {
            Ok(_) => bail!("expected rendering to reject a missing source image"),
            Err(error) => {
                if !expect_contains(&error.to_string(), "no `image:") {
                    bail!("unexpected error: {error}");
                }
                Ok(())
            }
        }
    }

    #[test]
    fn digest_manifest_rejects_mutable_tag() -> Result<()> {
        let message = rejection(check_kubernetes_image_pins_for_text(
            "infrastructure/k8s/deployment.digest.example.yaml",
            &deployment("hl7v2-rs:2.0.0"),
        ));
        if !expect_contains(&message, "must be pinned to an @sha256 digest") {
            bail!("unexpected error: {message}");
        }
        Ok(())
    }

    #[test]
    fn digest_manifest_accepts_pinned_image() -> Result<()> {
        check_kubernetes_image_pins_for_text(
            "infrastructure/k8s/deployment.digest.yaml",
            &deployment(&format!("hl7v2-rs@{DIGEST}")),
        )?;
        Ok(())
    }

    #[test]
    fn versioned_manifest_may_use_a_version_tag() -> Result<()> {
        check_kubernetes_image_pins_for_text(
            "infrastructure/k8s/deployment.yaml",
            &deployment("hl7v2-rs:2.0.0"),
        )?;
        Ok(())
    }

    #[test]
    fn always_pull_policy_requires_a_digest() -> Result<()> {
        let text = "apiVersion: apps/v1\nkind: Pod\nmetadata:\n  name: p\nspec:\n  containers:\n  - name: c\n    image: hl7v2-rs:2.0.0\n    imagePullPolicy: Always\n";
        let message = rejection(check_kubernetes_image_pins_for_text(
            "infrastructure/k8s/pod.yaml",
            text,
        ));
        if !expect_contains(&message, "imagePullPolicy Always") {
            bail!("unexpected error: {message}");
        }
        Ok(())
    }

    #[test]
    fn placeholder_is_allowed_in_templates_but_not_in_rendered_manifests() -> Result<()> {
        let text = "      containers:\n      - name: c\n        image: \"${HL7V2_IMAGE_DIGEST:?set it}\"\n";
        check_kubernetes_image_pins_for_text(
            "infrastructure/k8s/deployment.digest.template.yaml",
            text,
        )?;
        let message = rejection(verify_manifest_pins_text(text, DIGEST, "rendered"));
        if !expect_contains(&message, "unrendered placeholder") {
            bail!("unexpected error: {message}");
        }
        Ok(())
    }

    #[test]
    fn verify_manifest_pins_text_rejects_tag_and_digest_mismatch() -> Result<()> {
        let tag_only = rejection(verify_manifest_pins_text(
            &deployment("hl7v2-rs:2.0.0"),
            DIGEST,
            "m",
        ));
        if !expect_contains(&tag_only, "mutable tag") {
            bail!("unexpected error: {tag_only}");
        }
        let mismatched = rejection(verify_manifest_pins_text(
            &deployment(&format!("hl7v2-rs@{DIGEST}")),
            "sha256:2222",
            "m",
        ));
        if !expect_contains(&mismatched, "expected receipted digest") {
            bail!("unexpected error: {mismatched}");
        }
        let pinned =
            verify_manifest_pins_text(&deployment(&format!("hl7v2-rs@{DIGEST}")), DIGEST, "m")?;
        if pinned != 1 {
            bail!("expected one pinned image, got {pinned}");
        }
        Ok(())
    }

    #[test]
    fn repo_digest_prefers_matching_repository() {
        let digests = vec![
            "example.com/other@sha256:2222".to_string(),
            "hl7v2@sha256:1111".to_string(),
        ];
        assert_eq!(
            repo_digest_for_image(&digests, "hl7v2:2.0.0-local").as_deref(),
            Some("sha256:1111")
        );
        assert_eq!(
            image_repository("ghcr.io/example/hl7v2-rs:2.0.0"),
            "ghcr.io/example/hl7v2-rs"
        );
        assert_eq!(image_repository("hl7v2:2.0.0-local"), "hl7v2");
        assert_eq!(
            image_repository("registry.local:5000/hl7v2:2.0.0"),
            "registry.local:5000/hl7v2"
        );
    }

    #[test]
    fn is_hl7v2_image_name_matches_sidecar_names() {
        assert!(is_hl7v2_image_name("hl7v2:2.0.0-local"));
        assert!(is_hl7v2_image_name(
            "ghcr.io/effortlessmetrics/hl7v2-rs@sha256:abc"
        ));
        assert!(!is_hl7v2_image_name("postgres:16"));
    }

    #[test]
    fn image_tag_and_digest_helpers_disagree_on_pinned_refs() {
        assert_eq!(image_tag("hl7v2-rs:2.0.0"), Some("2.0.0"));
        assert_eq!(image_tag(&format!("hl7v2-rs@{DIGEST}")), None);
        assert!(image_digest(&format!("hl7v2-rs@{DIGEST}")).is_some());
        assert!(image_digest("hl7v2-rs:2.0.0").is_none());
    }
}
