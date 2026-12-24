#!/usr/bin/env node
'use strict';

const crypto = require('crypto');
const fs = require('fs');
const path = require('path');

// ASN.1 SPKI DER prefix for raw 32-byte Ed25519 public keys (RFC 8410).
const ED25519_SPKI_PREFIX = Buffer.from('302a300506032b6570032100', 'hex');

const DEFAULT_MAX_BODY_BYTES = 32 * 1024;
const DEFAULT_MAX_NOTES_CHARS = 1000;
const STRICT_SEMVER_RE = /^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$/;
// SemVer 2.0.0 with optional prerelease (numeric IDs disallow leading zeros; no +build).
const PRERELEASE_IDENT = '(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)';
const SEMVER_WITH_PRERELEASE_RE = new RegExp(
  `^(0|[1-9][0-9]*)\\.(0|[1-9][0-9]*)\\.(0|[1-9][0-9]*)(-${PRERELEASE_IDENT}(\\.${PRERELEASE_IDENT})*)?$`
);
const STRICT_TAG_RE = new RegExp(
  `^v(0|[1-9][0-9]*)\\.(0|[1-9][0-9]*)\\.(0|[1-9][0-9]*)(-${PRERELEASE_IDENT}(\\.${PRERELEASE_IDENT})*)?$`
);
const STRICT_B64_RE = /^[A-Za-z0-9+/]+={0,2}$/;
const RFC3339_RE =
  /^\d{4}-(0[1-9]|1[0-2])-(0[1-9]|[12]\d|3[01])[Tt]([01]\d|2[0-3]):[0-5]\d:[0-5]\d(\.\d+)?([Zz]|[+-]([01]\d|2[0-3]):[0-5]\d)$/;
const ASCII_CTRL_OR_WS_RE = /[\x00-\x20\x7f]/;
const ENCODED_TRAVERSAL_OR_SLASH_RE = /(%2e|%2f|%5c)/i;
const UTF8_DECODER = new TextDecoder('utf-8', { fatal: true });

const REQUIRED_STABLE_PLATFORMS = [
  'darwin-aarch64',
  'darwin-x86_64',
  'windows-x86_64',
  'windows-x86_64-nsis',
  'windows-x86_64-msi',
  'linux-x86_64',
  'linux-x86_64-appimage',
];

function decodeStrictUtf8(buf, label) {
  try {
    return UTF8_DECODER.decode(buf);
  } catch {
    throw new Error(`${label} is not valid UTF-8`);
  }
}

function decodeStrictBase64(b64, label) {
  if (typeof b64 !== 'string') {
    throw new Error(`${label} must be a string`);
  }
  if (!b64 || b64.length % 4 !== 0 || !STRICT_B64_RE.test(b64)) {
    throw new Error(`${label} is not valid base64`);
  }
  const buf = Buffer.from(b64, 'base64');
  if (buf.toString('base64') !== b64) {
    throw new Error(`${label} is not canonical base64`);
  }
  return buf;
}

/**
 * Decode a Tauri updater `pubkey` (base64-encoded 2-line minisign public key)
 * or raw 2-line minisign public key text into { keyId, rawKey, keyObject, untrustedComment }.
 */
function decodeMinisignPublicKey(pubkeyInput, { requireBase64 = false } = {}) {
  if (typeof pubkeyInput !== 'string' || !pubkeyInput) {
    throw new Error('Minisign public key is empty');
  }
  let text;
  if (requireBase64 || !pubkeyInput.includes('\n')) {
    text = decodeStrictUtf8(
      decodeStrictBase64(pubkeyInput, 'Minisign public key'),
      'Minisign public key'
    );
  } else {
    text = pubkeyInput;
  }
  const lines = text.replace(/\r\n/g, '\n').replace(/\n$/, '').split('\n');
  if (lines.length !== 2) {
    throw new Error(`Expected 2 lines in minisign public key, got ${lines.length}`);
  }
  const [untrustedComment, keyB64] = lines;
  if (!untrustedComment.startsWith('untrusted comment:')) {
    throw new Error('Minisign public key missing untrusted comment header');
  }
  const bin = decodeStrictBase64(keyB64, 'Minisign public key body');
  if (bin.length !== 42) {
    throw new Error(`Expected 42-byte minisign public key payload, got ${bin.length}`);
  }
  const alg0 = bin[0];
  const alg1 = bin[1];
  // 'Ed' (0x45 0x64) or 'ED' (0x45 0x44)
  if (alg0 !== 0x45 || (alg1 !== 0x64 && alg1 !== 0x44)) {
    throw new Error(
      `Unsupported minisign public key algorithm: 0x${alg0.toString(16)} 0x${alg1.toString(16)}`
    );
  }
  const keyId = bin.subarray(2, 10);
  const rawKey = bin.subarray(10, 42);
  const spki = Buffer.concat([ED25519_SPKI_PREFIX, rawKey]);
  const keyObject = crypto.createPublicKey({ key: spki, format: 'der', type: 'spki' });
  return {
    untrustedComment,
    keyId,
    rawKey,
    keyObject,
  };
}

/**
 * Decode a Tauri `.sig` payload (base64-encoded 4-line minisign signature)
 * into its structured fields, matching `minisign-verify` / `tauri-plugin-updater`.
 */
function decodeMinisignSignature(sigB64) {
  const text = decodeStrictUtf8(
    decodeStrictBase64(sigB64, 'Minisign signature'),
    'Minisign signature'
  );
  const lines = text.replace(/\r\n/g, '\n').replace(/\n$/, '').split('\n');
  if (lines.length !== 4) {
    throw new Error(`Expected 4 lines in minisign signature, got ${lines.length}`);
  }
  const [untrustedComment, sigLineB64, trustedLine, globalSigB64] = lines;
  if (!trustedLine.startsWith('trusted comment: ')) {
    throw new Error('Minisign signature missing "trusted comment: " prefix');
  }
  const bin1 = decodeStrictBase64(sigLineB64, 'Minisign signature body');
  if (bin1.length !== 74) {
    throw new Error(`Expected 74-byte minisign signature body, got ${bin1.length}`);
  }
  const globalSignature = decodeStrictBase64(globalSigB64, 'Minisign global signature');
  if (globalSignature.length !== 64) {
    throw new Error(`Expected 64-byte minisign global signature, got ${globalSignature.length}`);
  }
  const alg0 = bin1[0];
  const alg1 = bin1[1];
  let isPrehashed;
  if (alg0 === 0x45 && alg1 === 0x44) {
    isPrehashed = true; // 'ED'
  } else if (alg0 === 0x45 && alg1 === 0x64) {
    isPrehashed = false; // 'Ed'
  } else {
    throw new Error(
      `Unsupported minisign signature algorithm: 0x${alg0.toString(16)} 0x${alg1.toString(16)}`
    );
  }
  const keyId = bin1.subarray(2, 10);
  const signature = bin1.subarray(10, 74);
  const trustedComment = trustedLine.slice('trusted comment: '.length);
  const signedVersion = extractSignedVersion(trustedComment);
  return {
    untrustedComment,
    isPrehashed,
    keyId,
    signature,
    trustedComment,
    signedVersion,
    globalSignature,
  };
}

function extractSignedVersion(trustedComment) {
  for (const field of trustedComment.split('\t')) {
    if (field.startsWith('version:')) {
      return field.slice('version:'.length);
    }
  }
  return null;
}

function isValidRfc3339(value) {
  if (typeof value !== 'string' || !RFC3339_RE.test(value)) {
    return false;
  }
  const year = Number(value.slice(0, 4));
  const month = Number(value.slice(5, 7));
  const day = Number(value.slice(8, 10));
  const date = new Date(Date.UTC(year, month - 1, day));
  if (
    date.getUTCFullYear() !== year ||
    date.getUTCMonth() + 1 !== month ||
    date.getUTCDate() !== day
  ) {
    return false;
  }
  return !Number.isNaN(Date.parse(value));
}

/**
 * Cryptographically verify `artifactBytes` against a Tauri base64 `.sig` and
 * base64 `pubkey`, enforcing:
 *   1. Key ID equality
 *   2. Ed25519 signature over BLAKE2b-512(artifact) (prehashed 'ED') or raw bytes (legacy 'Ed')
 *   3. Ed25519 global signature over (signature || trustedComment)
 *   4. Signed version check (always rejects a mismatch when `version:` is present;
 *      rejects missing `version:` when `requireSignedVersion` is true).
 */
function verifyMinisignArtifact({
  pubkeyB64,
  sigB64,
  artifactBytes,
  expectedVersion = null,
  requireSignedVersion = false,
}) {
  if (!Buffer.isBuffer(artifactBytes) && !(artifactBytes instanceof Uint8Array)) {
    throw new Error('artifactBytes must be a Buffer or Uint8Array');
  }
  const pub = decodeMinisignPublicKey(pubkeyB64, { requireBase64: true });
  const sig = decodeMinisignSignature(sigB64);

  if (!pub.keyId.equals(sig.keyId)) {
    throw new Error(
      `Minisign key ID mismatch: pubkey=${pub.keyId.toString('hex')} sig=${sig.keyId.toString('hex')}`
    );
  }

  const payload = sig.isPrehashed
    ? crypto.createHash('blake2b512').update(artifactBytes).digest()
    : artifactBytes;

  const sigOk = crypto.verify(null, payload, pub.keyObject, sig.signature);
  if (!sigOk) {
    throw new Error('Minisign artifact Ed25519 signature verification failed');
  }

  const globalData = Buffer.concat([sig.signature, Buffer.from(sig.trustedComment, 'utf8')]);
  const globalOk = crypto.verify(null, globalData, pub.keyObject, sig.globalSignature);
  if (!globalOk) {
    throw new Error('Minisign global signature (trusted comment) verification failed');
  }

  if (expectedVersion !== null) {
    const normalizedExpected = String(expectedVersion).replace(/^v/, '');
    if (sig.signedVersion !== null) {
      const normalizedSigned = sig.signedVersion.replace(/^v/, '');
      if (normalizedSigned !== normalizedExpected) {
        throw new Error(
          `Signed version mismatch: signature has version '${sig.signedVersion}', expected '${expectedVersion}'`
        );
      }
    } else if (requireSignedVersion) {
      throw new Error(
        `Missing signed version in minisign trusted comment (requireSignedVersion=true; trusted comment='${sig.trustedComment}')`
      );
    }
  }

  return {
    keyId: pub.keyId.toString('hex'),
    isPrehashed: sig.isPrehashed,
    trustedComment: sig.trustedComment,
    signedVersion: sig.signedVersion,
  };
}

function isStrictSemver(version) {
  return typeof version === 'string' && STRICT_SEMVER_RE.test(version);
}

function isValidSemver(version, { allowPrerelease = false } = {}) {
  if (typeof version !== 'string') return false;
  return allowPrerelease
    ? SEMVER_WITH_PRERELEASE_RE.test(version)
    : STRICT_SEMVER_RE.test(version);
}

function isValidReleaseTag(tag) {
  return typeof tag === 'string' && STRICT_TAG_RE.test(tag);
}

/**
 * Convert release notes (markdown or plain text) into bounded plain text
 * (<= maxChars Unicode code points, control chars stripped except \n/\t),
 * matching `src-tauri/src/update.rs::sanitize_notes`.
 */
function sanitizePlainNotes(raw, maxChars = DEFAULT_MAX_NOTES_CHARS) {
  if (typeof raw !== 'string') return null;
  let text = raw.replace(/\r\n/g, '\n').replace(/\r/g, '\n');
  // Strip common markdown decorations while keeping readable structure.
  text = text
    .replace(/\[([^\]]+)\]\(([^)]+)\)/g, '$1')
    .replace(/^#{1,6}\s+(.+)$/gm, '$1:')
    .replace(/\*\*([^*]+)\*\*/g, '$1')
    .replace(/__([^_]+)__/g, '$1')
    .replace(/`([^`]+)`/g, '$1');
  // Strip ASCII/Unicode control chars except newline and tab.
  let cleaned = '';
  for (const ch of text) {
    const cp = ch.codePointAt(0);
    const isCtrl = (cp >= 0x00 && cp <= 0x1f) || (cp >= 0x7f && cp <= 0x9f);
    if (!isCtrl || ch === '\n' || ch === '\t') {
      cleaned += ch;
    }
  }
  // Collapse runs of 3+ blank lines.
  cleaned = cleaned.replace(/\n{3,}/g, '\n\n').trim();
  if (!cleaned) return null;
  const chars = Array.from(cleaned);
  if (chars.length <= maxChars) {
    return cleaned;
  }
  const truncated = chars.slice(0, Math.max(1, maxChars - 1)).join('').replace(/\s+$/, '');
  return `${truncated}…`;
}

/**
 * Extract the release section for `version` (e.g. "0.9.0", "v0.9.0", or "0.9.0-rc.1")
 * from a Keep-a-Changelog formatted `CHANGELOG.md`.
 * Returns `{ markdown, plainText }` or `null` when the version section is absent or empty.
 */
function extractChangelogNotes(changelogText, version, { maxChars = DEFAULT_MAX_NOTES_CHARS } = {}) {
  if (typeof changelogText !== 'string' || typeof version !== 'string') {
    return null;
  }
  const normalized = version.trim().replace(/^v/, '');
  if (!normalized || !isValidSemver(normalized, { allowPrerelease: true })) {
    return null;
  }
  const escaped = normalized.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const headingRe = new RegExp(`^##\\s+\\[?v?${escaped}\\]?(?:\\s|$|\\s*-)`);
  const lines = changelogText.replace(/\r\n/g, '\n').replace(/\r/g, '\n').split('\n');

  let startIdx = -1;
  for (let i = 0; i < lines.length; i += 1) {
    if (headingRe.test(lines[i])) {
      startIdx = i + 1;
      break;
    }
  }
  if (startIdx === -1) {
    return null;
  }

  const collected = [];
  for (let i = startIdx; i < lines.length; i += 1) {
    const line = lines[i];
    if (/^##\s+/.test(line) || /^\[[^\]]+\]:\s+https?:\/\//.test(line)) {
      break;
    }
    collected.push(line);
  }

  const markdown = collected.join('\n').trim();
  if (!markdown) {
    return null;
  }
  const plainText = sanitizePlainNotes(markdown, maxChars);
  if (!plainText) {
    return null;
  }
  return { markdown, plainText };
}

/**
 * Select the 4 required signed updater artifacts, failing on 0 or >1 matches
 * for any platform so cross-installer fallbacks or ambiguous asset lists are impossible.
 */
function selectSignedAssets(allAssets) {
  const byName = new Map();
  for (const asset of allAssets) {
    if (byName.has(asset.name)) {
      throw new Error(`Duplicate release asset name: ${asset.name}`);
    }
    byName.set(asset.name, asset);
  }

  const findUniqueSigned = (label, predicate) => {
    const matches = allAssets.filter(
      (a) => !a.name.endsWith('.sig') && predicate(a.name) && byName.has(`${a.name}.sig`)
    );
    if (matches.length === 0) {
      return { error: `missing ${label}` };
    }
    if (matches.length > 1) {
      const names = matches.map((m) => m.name).sort().join(', ');
      return { error: `ambiguous ${label} (matched ${matches.length}: ${names})` };
    }
    const artifact = matches[0];
    return { artifact, sigAsset: byName.get(`${artifact.name}.sig`) };
  };

  const mac = findUniqueSigned(
    'macOS universal (*.app.tar.gz + .sig)',
    (n) => n.endsWith('.app.tar.gz')
  );
  const winNsis = findUniqueSigned(
    'Windows x64 NSIS (*-setup.exe + .sig)',
    (n) => n.endsWith('-setup.exe')
  );
  const winMsi = findUniqueSigned(
    'Windows x64 MSI (*.msi + .sig)',
    (n) => n.endsWith('.msi')
  );
  const linux = findUniqueSigned(
    'Linux x64 AppImage (*.AppImage + .sig)',
    (n) => n.endsWith('.AppImage')
  );

  const errors = [mac, winNsis, winMsi, linux]
    .filter((entry) => entry.error)
    .map((entry) => entry.error);
  if (errors.length > 0) {
    const names = allAssets.map((a) => a.name).sort().join(', ');
    throw new Error(
      `Signed updater artifact check failed: ${errors.join('; ')}. Uploaded assets: [${names}]`
    );
  }

  return { mac, winNsis, winMsi, linux };
}

/**
 * Validate a serialized `latest.json` string against `src-tauri/src/update.rs::parse_manifest`
 * and `tauri-plugin-updater` expectations before uploading/publishing.
 */
function validateLatestJson({
  manifestText,
  expectedVersion,
  owner,
  repo,
  requiredPlatforms = REQUIRED_STABLE_PLATFORMS,
  maxBodyBytes = DEFAULT_MAX_BODY_BYTES,
  allowPrerelease = false,
}) {
  if (typeof manifestText !== 'string') {
    throw new Error('manifestText must be a string');
  }
  const byteLen = Buffer.byteLength(manifestText, 'utf8');
  if (byteLen > maxBodyBytes) {
    throw new Error(`latest.json size (${byteLen} bytes) exceeds limit (${maxBodyBytes} bytes)`);
  }

  let manifest;
  try {
    manifest = JSON.parse(manifestText);
  } catch (err) {
    throw new Error(`latest.json is not valid JSON: ${err.message}`);
  }
  if (!manifest || typeof manifest !== 'object' || Array.isArray(manifest)) {
    throw new Error('latest.json root must be a JSON object');
  }

  // Matches #[serde(deny_unknown_fields)] in src-tauri/src/update.rs::parse_manifest.
  const allowedTopKeys = new Set(['version', 'notes_url', 'notes', 'pub_date', 'platforms']);
  for (const key of Object.keys(manifest)) {
    if (!allowedTopKeys.has(key)) {
      throw new Error(`Unexpected top-level field in latest.json: '${key}'`);
    }
  }

  const normalizedExpected = String(expectedVersion).replace(/^v/, '');
  if (!isValidSemver(normalizedExpected, { allowPrerelease })) {
    throw new Error(
      allowPrerelease
        ? `Expected version '${expectedVersion}' is not valid SemVer 2.0.0`
        : `Expected stable version '${expectedVersion}' is not strict X.Y.Z`
    );
  }
  if (manifest.version !== normalizedExpected) {
    throw new Error(
      `latest.json version '${manifest.version}' does not match expected '${normalizedExpected}'`
    );
  }

  const expectedNotesUrl = `https://github.com/${owner}/${repo}/releases/tag/v${normalizedExpected}`;
  if (manifest.notes_url !== expectedNotesUrl) {
    throw new Error(
      `latest.json notes_url '${manifest.notes_url}' does not match canonical '${expectedNotesUrl}'`
    );
  }

  if (
    manifest.notes !== undefined &&
    manifest.notes !== null &&
    typeof manifest.notes !== 'string'
  ) {
    throw new Error('latest.json notes must be a string or null');
  }

  if (!isValidRfc3339(manifest.pub_date)) {
    throw new Error(`latest.json pub_date must be valid RFC 3339: '${manifest.pub_date}'`);
  }

  if (
    !manifest.platforms ||
    typeof manifest.platforms !== 'object' ||
    Array.isArray(manifest.platforms)
  ) {
    throw new Error('latest.json missing platforms object');
  }

  for (const platformKey of requiredPlatforms) {
    if (!Object.prototype.hasOwnProperty.call(manifest.platforms, platformKey)) {
      throw new Error(`latest.json missing required platform key '${platformKey}'`);
    }
  }

  const expectedPrefix = `https://github.com/${owner}/${repo}/releases/download/v${normalizedExpected}/`;
  const expectedPathPrefix = `/${owner}/${repo}/releases/download/v${normalizedExpected}/`;
  for (const [platformKey, entry] of Object.entries(manifest.platforms)) {
    if (!entry || typeof entry !== 'object' || Array.isArray(entry)) {
      throw new Error(`Platform '${platformKey}' entry must be an object`);
    }
    const keys = Object.keys(entry);
    if (keys.length !== 2 || !keys.includes('signature') || !keys.includes('url')) {
      throw new Error(
        `Platform '${platformKey}' must contain only 'signature' and 'url' fields (got: ${keys.join(', ')})`
      );
    }
    if (
      typeof entry.url !== 'string' ||
      ASCII_CTRL_OR_WS_RE.test(entry.url) ||
      !entry.url.startsWith(expectedPrefix)
    ) {
      throw new Error(
        `Platform '${platformKey}' url '${entry.url}' must start with '${expectedPrefix}'`
      );
    }
    if (entry.url.includes('?') || entry.url.includes('#')) {
      throw new Error(`Platform '${platformKey}' url failed safety checks: '${entry.url}'`);
    }
    const parsedUrl = new URL(entry.url);
    const remainder = entry.url.slice(expectedPrefix.length);
    let decodedRemainder;
    try {
      decodedRemainder = decodeURIComponent(remainder);
    } catch {
      throw new Error(`Platform '${platformKey}' url has invalid percent-encoding: '${entry.url}'`);
    }
    const parsedFile = parsedUrl.pathname.startsWith(expectedPathPrefix)
      ? parsedUrl.pathname.slice(expectedPathPrefix.length)
      : '';
    if (
      parsedUrl.protocol !== 'https:' ||
      parsedUrl.hostname !== 'github.com' ||
      parsedUrl.username ||
      parsedUrl.password ||
      parsedUrl.port ||
      parsedUrl.search ||
      parsedUrl.hash ||
      !parsedUrl.href.startsWith(expectedPrefix) ||
      !remainder ||
      remainder === '.' ||
      remainder === '..' ||
      remainder.includes('/') ||
      remainder.includes('\\') ||
      remainder.includes('..') ||
      ENCODED_TRAVERSAL_OR_SLASH_RE.test(remainder) ||
      decodedRemainder === '.' ||
      decodedRemainder === '..' ||
      decodedRemainder.includes('/') ||
      decodedRemainder.includes('\\') ||
      decodedRemainder.includes('..') ||
      !parsedFile ||
      parsedFile === '.' ||
      parsedFile === '..' ||
      parsedFile.includes('/')
    ) {
      throw new Error(`Platform '${platformKey}' url failed safety checks: '${entry.url}'`);
    }
    // Validate base64 minisign structure for every embedded signature.
    decodeMinisignSignature(entry.signature);
  }

  return {
    byteLen,
    platformCount: Object.keys(manifest.platforms).length,
    version: manifest.version,
  };
}

function readUpdaterConfig(tauriConfPath) {
  const raw = fs.readFileSync(tauriConfPath, 'utf8');
  const conf = JSON.parse(raw);
  const updater = conf?.plugins?.updater;
  if (!updater || typeof updater.pubkey !== 'string' || !updater.pubkey) {
    throw new Error(`Missing plugins.updater.pubkey in ${tauriConfPath}`);
  }
  return {
    version: conf.version,
    pubkey: updater.pubkey,
    endpoints: Array.isArray(updater.endpoints) ? updater.endpoints : [],
    requireSignedVersion: Boolean(updater.requireSignedVersion),
  };
}

function cli(argv) {
  const [cmd, ...rest] = argv;
  if (cmd === 'check-config') {
    const confPath = rest[0] || path.join('src-tauri', 'tauri.conf.json');
    const cfg = readUpdaterConfig(confPath);
    const decoded = decodeMinisignPublicKey(cfg.pubkey, { requireBase64: true });
    if (cfg.endpoints.length === 0) {
      throw new Error(`No plugins.updater.endpoints configured in ${confPath}`);
    }
    for (const ep of cfg.endpoints) {
      const parsed = new URL(ep);
      if (parsed.protocol !== 'https:') {
        throw new Error(`Updater endpoint must use https:// (got '${ep}')`);
      }
    }
    console.log(
      JSON.stringify({
        ok: true,
        version: cfg.version,
        keyId: decoded.keyId.toString('hex'),
        endpoints: cfg.endpoints,
        requireSignedVersion: cfg.requireSignedVersion,
      })
    );
    return;
  }
  if (cmd === 'verify-artifact') {
    const [confPath, artifactPath, sigPath, expectedVersion] = rest;
    if (!confPath || !artifactPath || !sigPath) {
      throw new Error(
        'Usage: verify_release_manifest.js verify-artifact <tauri.conf.json> <artifact> <sig> [expectedVersion]'
      );
    }
    const cfg = readUpdaterConfig(confPath);
    const artifactBytes = fs.readFileSync(artifactPath);
    const sigB64 = fs.readFileSync(sigPath, 'utf8').trim();
    const res = verifyMinisignArtifact({
      pubkeyB64: cfg.pubkey,
      sigB64,
      artifactBytes,
      expectedVersion: expectedVersion || null,
      requireSignedVersion: cfg.requireSignedVersion,
    });
    console.log(JSON.stringify({ ok: true, ...res }));
    return;
  }
  if (cmd === 'validate-manifest') {
    const allowPrerelease = rest.includes('--allow-prerelease');
    const positional = rest.filter((arg) => arg !== '--allow-prerelease');
    const [manifestPath, expectedVersion, owner, repo] = positional;
    if (!manifestPath || !expectedVersion || !owner || !repo) {
      throw new Error(
        'Usage: verify_release_manifest.js validate-manifest <latest.json> <version> <owner> <repo> [--allow-prerelease]'
      );
    }
    const manifestText = fs.readFileSync(manifestPath, 'utf8');
    const res = validateLatestJson({
      manifestText,
      expectedVersion,
      owner,
      repo,
      allowPrerelease,
    });
    console.log(JSON.stringify({ ok: true, ...res }));
    return;
  }
  if (cmd === 'extract-notes') {
    const [changelogPath, version] = rest;
    if (!changelogPath || !version) {
      throw new Error(
        'Usage: verify_release_manifest.js extract-notes <CHANGELOG.md> <version>'
      );
    }
    const text = fs.readFileSync(changelogPath, 'utf8');
    const extracted = extractChangelogNotes(text, version);
    console.log(JSON.stringify({ ok: Boolean(extracted), ...(extracted || {}) }));
    return;
  }
  throw new Error(
    `Unknown command '${cmd || ''}'. Expected: check-config | verify-artifact | validate-manifest | extract-notes`
  );
}

if (require.main === module) {
  try {
    cli(process.argv.slice(2));
  } catch (err) {
    console.error(`verify_release_manifest error: ${err.message}`);
    process.exit(1);
  }
}

module.exports = {
  DEFAULT_MAX_BODY_BYTES,
  DEFAULT_MAX_NOTES_CHARS,
  REQUIRED_STABLE_PLATFORMS,
  decodeMinisignPublicKey,
  decodeMinisignSignature,
  extractSignedVersion,
  verifyMinisignArtifact,
  isStrictSemver,
  isValidSemver,
  isValidReleaseTag,
  sanitizePlainNotes,
  extractChangelogNotes,
  selectSignedAssets,
  validateLatestJson,
  readUpdaterConfig,
};
