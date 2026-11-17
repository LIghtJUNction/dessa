# Model manifests and storage

`dessa setup` installs the files described by a trusted manifest. As of 2026-11-17, [Block's official Dessa page](https://block.xyz/dessa) provides demonstrations and a waitlist; this project has not verified a public model download, model license, or inference contract. Supply a manifest when you have legitimate access to the required artifacts. A usable engine remains a separate requirement for speech sessions.

## Manifest format

A manifest is a UTF-8 JSON object following [model-manifest.schema.json](model-manifest.schema.json). Unknown fields are rejected. The complete document must fit within 1 MiB.

| Field | Meaning |
| --- | --- |
| `schema_version` | Integer `1`. |
| `model_id` | Publisher's model identifier; 1–256 UTF-8 bytes and not whitespace-only. |
| `revision` | An identifiable model revision; 1–256 UTF-8 bytes and not whitespace-only. |
| `license` | The license or access terms applying to these artifacts; 1–256 UTF-8 bytes and not whitespace-only. This field records the declaration without validating its legal terms. |
| `source_url` | Publisher or project provenance URL. It is recorded in the receipt. |
| `files` | Between 1 and 4,096 artifact entries. |
| `files[].path` | Portable relative path within the installed model, with `/` separating directories; at most 1,024 UTF-8 bytes. |
| `files[].url` | Download URL for the exact file bytes. |
| `files[].size` | Exact uncompressed byte count, as an unsigned 64-bit integer. |
| `files[].sha256` | SHA-256 of those bytes, as exactly 64 hexadecimal characters. Uppercase and lowercase are accepted. |

Paths must contain normal, nonempty components. Absolute paths, `.` and `..`, backslashes, drive prefixes, control characters, Windows device names, and Windows-forbidden filename characters are rejected. Components cannot end in a period or space. Paths must be unique without case distinctions and cannot conflict as a file and a parent directory. These cross-file and platform rules are checked by the runtime in addition to the structural JSON Schema.

URLs use HTTPS. HTTP is accepted only for `localhost` or a literal loopback IP address, which supports local artifact servers and automated tests. Embedded usernames/passwords and URL fragments are rejected. Redirect destinations must satisfy the same rules, and the redirect chain is bounded. Signed query parameters can be used, so manifests and receipts containing them should be kept private. Download progress logs include artifact paths and byte counts, without logging URLs.

### Documentation example

The following example describes the five bytes `hello` at an illustrative `example.org` address. That address does not provide a model download. Use metadata from the artifact publisher for an installation.

```json
{
  "schema_version": 1,
  "model_id": "documentation-fixture",
  "revision": "fixture-1",
  "license": "MIT",
  "source_url": "https://example.org/documentation-fixture",
  "files": [
    {
      "path": "fixture.txt",
      "url": "https://example.org/documentation-fixture/fixture.txt",
      "size": 5,
      "sha256": "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
    }
  ]
}
```

## Trust and integrity

Obtain the manifest and its declared checksums from a publisher you trust. SHA-256 detects file corruption and content that differs from the manifest. Publisher authenticity depends on how you obtain and verify the manifest; the downloader does not validate a publisher signature. An attacker who replaces both a manifest and its artifacts can supply matching checksums.

Manifests contain file descriptions only. Setup does not execute hooks, install an inference runtime, or grant rights to use a model. Confirm the publisher's license and supply a compatible engine separately.

## Install and update

With a trusted local manifest saved as `model-manifest.json`:

```sh
dessa setup --manifest ./model-manifest.json
dessa status
dessa update --model
```

`setup` also accepts an HTTPS manifest URL. Local manifest paths are resolved to absolute paths when installed. `update --model` re-reads the recorded manifest source; pass `--manifest` to select another source. Repeating setup for the active manifest verifies the installed files and reuses that installation when its contents are intact. An update with a different manifest downloads and verifies the new revision before activation.

The downloader streams each file to disk and verifies its exact length and SHA-256. Interrupted downloads keep their partial bytes. Retried requests send a byte `Range`, with `If-Range` when a strong ETag or Last-Modified value is available. A server returning a full `200` response causes a clean restart of that file. `206` responses must have consistent range bounds and total size. A consistent `416` rejection causes a full retry; its error body is never accepted as an artifact.

Transient network and server failures receive up to four attempts per invocation. Once retries are exhausted, running the same setup command resumes the preserved partial download. Hash mismatches remove corrupt partial bytes and leave the current installation active. Progress includes the artifact name, resume offset, periodic byte counts no more often than about every two seconds, and successful SHA-256 verification.

## Transactional storage

All model state is held beneath the selected data directory's `models` child. A storage marker identifies this managed directory. Setup, update, and uninstall acquire an exclusive `.dessa-models.lock` file in the data directory; a competing operation returns a busy error.

| Location relative to the data directory | Purpose |
| --- | --- |
| `models/.dessa-managed-v1` | Ownership marker required before removing model storage. |
| `models/downloads/<manifest-sha256>/partial/` | Partial file bodies and HTTP validator metadata. |
| `models/downloads/<manifest-sha256>/payload/` | Completely verified files awaiting activation. |
| `models/installed/<installation-id>/payload/` | An immutable installation's artifact files. |
| `models/installed/<installation-id>/manifest.json` | The normalized manifest used for this installation. |
| `models/installed/<installation-id>/receipt.json` | Installation metadata. |
| `models/current.json` | The atomically replaced receipt identifying the active installation. |

The manifest hash is calculated from the normalized, pretty-printed manifest. It selects a stable staging directory for retries. After every artifact passes verification, setup renames the complete staging directory into a unique installation directory and atomically replaces the current receipt. A failed download or verification preserves the previous active receipt. Successfully installed older revisions remain on disk until model uninstall, allowing a running engine to continue using its existing files.

Receipts contain `model_id`, `revision`, `license`, `source_url`, `manifest_source`, `installed_at_unix`, `manifest_sha256`, `installation_id`, and the absolute `path` to the installation's `payload` directory. The timestamp is seconds since the Unix epoch. Receipt paths are checked against managed storage before being accepted. `dessa status` reads installation metadata without downloading files, rehashing a model, or creating directories; engine readiness is reported separately by the service.

## Remove model files

```sh
dessa uninstall --model
```

This removes every installed revision and incomplete download within the marked `models` directory. The CLI, configuration, and unrelated data remain in place. Repeating the command is safe. An unmarked model directory or a symlink used as the model storage root is rejected instead of being recursively removed.
