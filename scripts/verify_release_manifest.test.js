'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const path = require('node:path');

const verifier = require('./verify_release_manifest');

function makeMinisignFixture({
  artifactBytes = Buffer.from('clipocr-binary-payload-v0.6.1'),
  trustedComment = 'timestamp:1766500000\tfile:ClipOCR.app.tar.gz\tversion:0.6.1',
  prehashed = true,
  keyIdHex = '174ee988c36a963d',
} = {}) {
  const { publicKey, privateKey } = crypto.generateKeyPairSync('ed25519');
  const spki = publicKey.export({ format: 'der', type: 'spki' });
  const rawPub = spki.subarray(spki.length - 32);
  const keyId = Buffer.from(keyIdHex, 'hex');
  assert.equal(keyId.length, 8);

  const pubPayload = Buffer.concat([Buffer.from('Ed', 'ascii'), keyId, rawPub]);
  const pubText = [
    `untrusted comment: minisign public key: ${keyIdHex.toUpperCase()}`,
    pubPayload.toString('base64'),
  ].join('\n') + '\n';
  const pubkeyB64 = Buffer.from(pubText, 'utf8').toString('base64');

  const sigAlg = Buffer.from(prehashed ? 'ED' : 'Ed', 'ascii');
  const payload = prehashed
    ? crypto.createHash('blake2b512').update(artifactBytes).digest()
    : artifactBytes;
  const sigBytes = crypto.sign(null, payload, privateKey);
  const bin1 = Buffer.concat([sigAlg, keyId, sigBytes]);
  const globalData = Buffer.concat([sigBytes, Buffer.from(trustedComment, 'utf8')]);
  const globalSig = crypto.sign(null, globalData, privateKey);

  const sigText = [
    `untrusted comment: signature from minisign secret key`,
    bin1.toString('base64'),
    `trusted comment: ${trustedComment}`,
    globalSig.toString('base64'),
  ].join('\n') + '\n';
  const sigB64 = Buffer.from(sigText, 'utf8').toString('base64');

  return { pubkeyB64, sigB64, artifactBytes, keyIdHex, trustedComment, privateKey };
}

test('decodes real repository src-tauri/tauri.conf.json pubkey', () => {
  const confPath = path.resolve(__dirname, '..', 'src-tauri', 'tauri.conf.json');
  const cfg = verifier.readUpdaterConfig(confPath);
  const decoded = verifier.decodeMinisignPublicKey(cfg.pubkey);
  assert.equal(decoded.rawKey.length, 32);
  assert.equal(decoded.keyId.length, 8);
  assert.ok(cfg.endpoints.some((u) => u.includes('/releases/latest/download/latest.json')));
});

test('verifies valid prehashed (ED) and legacy (Ed) minisign signatures', () => {
  for (const prehashed of [true, false]) {
    const fix = makeMinisignFixture({ prehashed });
    const res = verifier.verifyMinisignArtifact({
      pubkeyB64: fix.pubkeyB64,
      sigB64: fix.sigB64,
      artifactBytes: fix.artifactBytes,
      expectedVersion: '0.6.1',
      requireSignedVersion: true,
    });
    assert.equal(res.isPrehashed, prehashed);
    assert.equal(res.signedVersion, '0.6.1');
    assert.equal(res.keyId, fix.keyIdHex);
  }
});

test('rejects tampered artifact bytes, wrong key, tampered trusted comment, and version mismatch', () => {
  const fix = makeMinisignFixture();

  // Tampered artifact
  assert.throws(
    () =>
      verifier.verifyMinisignArtifact({
        pubkeyB64: fix.pubkeyB64,
        sigB64: fix.sigB64,
        artifactBytes: Buffer.from('tampered-bytes'),
        expectedVersion: '0.6.1',
      }),
    /Ed25519 signature verification failed/
  );

  // Wrong keypair (different key ID)
  const other = makeMinisignFixture({ keyIdHex: 'deadbeefcafebabe' });
  assert.throws(
    () =>
      verifier.verifyMinisignArtifact({
        pubkeyB64: other.pubkeyB64,
        sigB64: fix.sigB64,
        artifactBytes: fix.artifactBytes,
      }),
    /key ID mismatch/
  );

  // Wrong keypair with colliding key ID
  const colliding = makeMinisignFixture({ keyIdHex: fix.keyIdHex });
  assert.throws(
    () =>
      verifier.verifyMinisignArtifact({
        pubkeyB64: colliding.pubkeyB64,
        sigB64: fix.sigB64,
        artifactBytes: fix.artifactBytes,
      }),
    /Ed25519 signature verification failed/
  );

  // Tampered trusted comment (invalid global signature)
  const decodedSig = Buffer.from(fix.sigB64, 'base64').toString('utf8');
  const tamperedSigB64 = Buffer.from(
    decodedSig.replace('version:0.6.1', 'version:9.9.9'),
    'utf8'
  ).toString('base64');
  assert.throws(
    () =>
      verifier.verifyMinisignArtifact({
        pubkeyB64: fix.pubkeyB64,
        sigB64: tamperedSigB64,
        artifactBytes: fix.artifactBytes,
      }),
    /global signature/
  );

  // Valid signature whose signed version mismatches expected version
  assert.throws(
    () =>
      verifier.verifyMinisignArtifact({
        pubkeyB64: fix.pubkeyB64,
        sigB64: fix.sigB64,
        artifactBytes: fix.artifactBytes,
        expectedVersion: '0.6.2',
        requireSignedVersion: false,
      }),
    /Signed version mismatch/
  );
});

test('handles missing version in trusted comment according to requireSignedVersion', () => {
  const fix = makeMinisignFixture({
    trustedComment: 'timestamp:1766500000\tfile:ClipOCR.app.tar.gz',
  });

  // Allowed when requireSignedVersion is false
  const ok = verifier.verifyMinisignArtifact({
    pubkeyB64: fix.pubkeyB64,
    sigB64: fix.sigB64,
    artifactBytes: fix.artifactBytes,
    expectedVersion: '0.6.1',
    requireSignedVersion: false,
  });
  assert.equal(ok.signedVersion, null);

  // Rejected when requireSignedVersion is true
  assert.throws(
    () =>
      verifier.verifyMinisignArtifact({
        pubkeyB64: fix.pubkeyB64,
        sigB64: fix.sigB64,
        artifactBytes: fix.artifactBytes,
        expectedVersion: '0.6.1',
        requireSignedVersion: true,
      }),
    /Missing signed version/
  );
});

test('strict semver and release tag regex reject leading zeros and malformed suffixes', () => {
  assert.equal(verifier.isStrictSemver('0.6.0'), true);
  assert.equal(verifier.isStrictSemver('10.20.30'), true);
  assert.equal(verifier.isStrictSemver('01.6.0'), false);
  assert.equal(verifier.isStrictSemver('0.06.0'), false);
  assert.equal(verifier.isStrictSemver('0.6.0-rc.1'), false);

  assert.equal(verifier.isValidReleaseTag('v0.6.0'), true);
  assert.equal(verifier.isValidReleaseTag('v0.6.0-rc.1'), true);
  assert.equal(verifier.isValidReleaseTag('v0.06.0'), false);
  assert.equal(verifier.isValidReleaseTag('v0.6.0-'), false);
  assert.equal(verifier.isValidReleaseTag('v0.6.0-rc..1'), false);
  assert.equal(verifier.isValidReleaseTag('0.6.0'), false);
});

test('selectSignedAssets enforces exact uniqueness and requires both Windows NSIS and MSI', () => {
  const fullAssets = [
    { name: 'ClipOCR_universal.app.tar.gz' },
    { name: 'ClipOCR_universal.app.tar.gz.sig' },
    { name: 'ClipOCR_0.6.1_x64-setup.exe' },
    { name: 'ClipOCR_0.6.1_x64-setup.exe.sig' },
    { name: 'ClipOCR_0.6.1_x64_en-US.msi' },
    { name: 'ClipOCR_0.6.1_x64_en-US.msi.sig' },
    { name: 'ClipOCR_0.6.1_amd64.AppImage' },
    { name: 'ClipOCR_0.6.1_amd64.AppImage.sig' },
    { name: 'ClipOCR_0.6.1_universal.dmg' },
  ];
  const selected = verifier.selectSignedAssets(fullAssets);
  assert.equal(selected.mac.artifact.name, 'ClipOCR_universal.app.tar.gz');
  assert.equal(selected.winNsis.artifact.name, 'ClipOCR_0.6.1_x64-setup.exe');
  assert.equal(selected.winMsi.artifact.name, 'ClipOCR_0.6.1_x64_en-US.msi');
  assert.equal(selected.linux.artifact.name, 'ClipOCR_0.6.1_amd64.AppImage');

  // Missing MSI .sig must fail (no cross-installer fallback)
  assert.throws(
    () =>
      verifier.selectSignedAssets(
        fullAssets.filter((a) => a.name !== 'ClipOCR_0.6.1_x64_en-US.msi.sig')
      ),
    /missing Windows x64 MSI/
  );

  // Ambiguous duplicate matching artifacts must fail
  assert.throws(
    () =>
      verifier.selectSignedAssets([
        ...fullAssets,
        { name: 'ClipOCR_0.6.1_arm64.AppImage' },
        { name: 'ClipOCR_0.6.1_arm64.AppImage.sig' },
      ]),
    /ambiguous Linux x64 AppImage/
  );
});

test('validateLatestJson validates canonical manifest and rejects schema/URL/size violations', () => {
  const fix = makeMinisignFixture();
  const baseUrl = 'https://github.com/cortexuvula/clip-ocr/releases/download/v0.6.1';
  const makeManifest = () => ({
    version: '0.6.1',
    notes: 'ClipOCR v0.6.1 — see release notes on GitHub.',
    notes_url: 'https://github.com/cortexuvula/clip-ocr/releases/tag/v0.6.1',
    pub_date: '2026-12-24T12:00:00.000Z',
    platforms: {
      'darwin-aarch64': { signature: fix.sigB64, url: `${baseUrl}/ClipOCR.app.tar.gz` },
      'darwin-x86_64': { signature: fix.sigB64, url: `${baseUrl}/ClipOCR.app.tar.gz` },
      'windows-x86_64': { signature: fix.sigB64, url: `${baseUrl}/ClipOCR_0.6.1_x64-setup.exe` },
      'windows-x86_64-nsis': {
        signature: fix.sigB64,
        url: `${baseUrl}/ClipOCR_0.6.1_x64-setup.exe`,
      },
      'windows-x86_64-msi': {
        signature: fix.sigB64,
        url: `${baseUrl}/ClipOCR_0.6.1_x64_en-US.msi`,
      },
      'linux-x86_64': { signature: fix.sigB64, url: `${baseUrl}/ClipOCR_0.6.1_amd64.AppImage` },
      'linux-x86_64-appimage': {
        signature: fix.sigB64,
        url: `${baseUrl}/ClipOCR_0.6.1_amd64.AppImage`,
      },
    },
  });

  const ok = verifier.validateLatestJson({
    manifestText: JSON.stringify(makeManifest(), null, 2) + '\n',
    expectedVersion: '0.6.1',
    owner: 'cortexuvula',
    repo: 'clip-ocr',
  });
  assert.equal(ok.version, '0.6.1');
  assert.equal(ok.platformCount, 7);

  // Unknown top-level field
  const badField = { ...makeManifest(), extra: true };
  assert.throws(
    () =>
      verifier.validateLatestJson({
        manifestText: JSON.stringify(badField),
        expectedVersion: '0.6.1',
        owner: 'cortexuvula',
        repo: 'clip-ocr',
      }),
    /Unexpected top-level field/
  );

  // Wrong version in download URL
  const wrongUrl = makeManifest();
  wrongUrl.platforms['linux-x86_64'].url =
    'https://github.com/cortexuvula/clip-ocr/releases/download/v0.6.0/ClipOCR.AppImage';
  assert.throws(
    () =>
      verifier.validateLatestJson({
        manifestText: JSON.stringify(wrongUrl),
        expectedVersion: '0.6.1',
        owner: 'cortexuvula',
        repo: 'clip-ocr',
      }),
    /must start with/
  );

  // Encoded traversal, single-dot, encoded-dot, bare query/fragment, and ASCII whitespace/control in download URL
  for (const badAsset of [
    '.',
    '%2e',
    'app%2eAppImage',
    '%2e%2e/evil.AppImage',
    '%2e%2e%2fevil.AppImage',
    'foo%5cbar.AppImage',
    'foo%2fbar.AppImage',
    'ClipOCR.AppImage?',
    'ClipOCR.AppImage#',
    'ClipOCR.AppImage ',
    'ClipOCR.AppImage\t',
    'ClipOCR.AppImage\n',
  ]) {
    const traversal = makeManifest();
    traversal.platforms['linux-x86_64'].url = `${baseUrl}/${badAsset}`;
    assert.throws(
      () =>
        verifier.validateLatestJson({
          manifestText: JSON.stringify(traversal),
          expectedVersion: '0.6.1',
          owner: 'cortexuvula',
          repo: 'clip-ocr',
        }),
      /failed safety checks|must start with/
    );
  }

  // Non-string notes rejected (null and omitted allowed)
  for (const badNotes of [123, true, {}, []]) {
    const bad = makeManifest();
    bad.notes = badNotes;
    assert.throws(
      () =>
        verifier.validateLatestJson({
          manifestText: JSON.stringify(bad),
          expectedVersion: '0.6.1',
          owner: 'cortexuvula',
          repo: 'clip-ocr',
        }),
      /notes must be a string or null/
    );
  }
  const nullNotes = makeManifest();
  nullNotes.notes = null;
  assert.equal(
    verifier.validateLatestJson({
      manifestText: JSON.stringify(nullNotes),
      expectedVersion: '0.6.1',
      owner: 'cortexuvula',
      repo: 'clip-ocr',
    }).version,
    '0.6.1'
  );

  // Non-RFC-3339 or impossible calendar pub_date rejected
  for (const badDate of ['2026-12-24', 'Dec 24, 2026', '2026-02-31T00:00:00Z', '2026-12-24 12:00:00Z']) {
    const bad = makeManifest();
    bad.pub_date = badDate;
    assert.throws(
      () =>
        verifier.validateLatestJson({
          manifestText: JSON.stringify(bad),
          expectedVersion: '0.6.1',
          owner: 'cortexuvula',
          repo: 'clip-ocr',
        }),
      /pub_date must be valid RFC 3339/
    );
  }

  // Leading/trailing whitespace in embedded signature rejected (tauri-plugin-updater base64 parity)
  for (const wsSig of [`${fix.sigB64}\n`, ` ${fix.sigB64}`, `${fix.sigB64} `]) {
    const bad = makeManifest();
    bad.platforms['linux-x86_64'].signature = wsSig;
    assert.throws(
      () =>
        verifier.validateLatestJson({
          manifestText: JSON.stringify(bad),
          expectedVersion: '0.6.1',
          owner: 'cortexuvula',
          repo: 'clip-ocr',
        }),
      /not valid base64/
    );
  }

  // Oversize manifest
  assert.throws(
    () =>
      verifier.validateLatestJson({
        manifestText: JSON.stringify(makeManifest()),
        expectedVersion: '0.6.1',
        owner: 'cortexuvula',
        repo: 'clip-ocr',
        maxBodyBytes: 512,
      }),
    /exceeds limit/
  );
});

test('enforces strict minisign encoding, UTF-8, base64 pubkey, and empty version: parity', () => {
  const fix = makeMinisignFixture();

  // Leading/trailing whitespace in pubkey or signature must be rejected
  assert.throws(
    () => verifier.decodeMinisignPublicKey(`${fix.pubkeyB64}\n`, { requireBase64: true }),
    /not valid base64/
  );
  assert.throws(
    () => verifier.decodeMinisignPublicKey(` ${fix.pubkeyB64}`, { requireBase64: true }),
    /not valid base64/
  );
  assert.throws(() => verifier.decodeMinisignSignature(`${fix.sigB64}\n`), /not valid base64/);

  // Raw 2-line minisign pubkey rejected when requireBase64: true (check-config parity)
  const rawPubText = Buffer.from(fix.pubkeyB64, 'base64').toString('utf8');
  assert.equal(verifier.decodeMinisignPublicKey(rawPubText).rawKey.length, 32);
  assert.throws(
    () => verifier.decodeMinisignPublicKey(rawPubText, { requireBase64: true }),
    /not valid base64/
  );

  // Trailing space on final base64 line of decoded minisign payload rejected
  const pubWithTrailingSpace = Buffer.from(rawPubText.replace(/\n$/, ' \n'), 'utf8').toString('base64');
  assert.throws(
    () => verifier.decodeMinisignPublicKey(pubWithTrailingSpace, { requireBase64: true }),
    /not valid base64/
  );
  const rawSigText = Buffer.from(fix.sigB64, 'base64').toString('utf8');
  const sigWithTrailingSpace = Buffer.from(rawSigText.replace(/\n$/, ' \n'), 'utf8').toString('base64');
  assert.throws(() => verifier.decodeMinisignSignature(sigWithTrailingSpace), /not valid base64/);

  // Invalid UTF-8 inside base64-decoded pubkey or signature must be rejected
  const invalidUtf8B64 = Buffer.from([0xff, 0xfe, 0xfd]).toString('base64');
  assert.throws(
    () => verifier.decodeMinisignPublicKey(invalidUtf8B64, { requireBase64: true }),
    /not valid UTF-8/
  );
  assert.throws(() => verifier.decodeMinisignSignature(invalidUtf8B64), /not valid UTF-8/);

  // Empty `version:` field in trusted comment must be treated as "" (not absent) and fail mismatch
  // even when requireSignedVersion is false (matching tauri-plugin-updater).
  assert.equal(verifier.extractSignedVersion('timestamp:1\tfile:app\tversion:'), '');
  const emptyVerFix = makeMinisignFixture({
    trustedComment: 'timestamp:1766500000\tfile:ClipOCR.app.tar.gz\tversion:',
  });
  assert.throws(
    () =>
      verifier.verifyMinisignArtifact({
        pubkeyB64: emptyVerFix.pubkeyB64,
        sigB64: emptyVerFix.sigB64,
        artifactBytes: emptyVerFix.artifactBytes,
        expectedVersion: '0.6.1',
        requireSignedVersion: false,
      }),
    /Signed version mismatch/
  );
});

test('supports SemVer 2.0.0 prerelease validation for beta.json manifests', () => {
  assert.equal(verifier.isValidSemver('0.9.0-rc.1', { allowPrerelease: true }), true);
  assert.equal(verifier.isValidSemver('0.9.0-beta.2', { allowPrerelease: true }), true);
  assert.equal(verifier.isValidSemver('0.9.0-alpha.0', { allowPrerelease: true }), true);
  assert.equal(verifier.isValidSemver('0.9.0-rc.01', { allowPrerelease: true }), false);
  assert.equal(verifier.isValidSemver('0.9.0-', { allowPrerelease: true }), false);
  assert.equal(verifier.isValidSemver('0.9.0+build.1', { allowPrerelease: true }), false);
  assert.equal(verifier.isValidSemver('0.9.0-rc.1', { allowPrerelease: false }), false);
  assert.equal(verifier.isValidReleaseTag('v0.9.0-rc.01'), false);

  const fix = makeMinisignFixture({
    trustedComment: 'timestamp:1766500000\tfile:ClipOCR.app.tar.gz\tversion:0.9.0-rc.1',
  });
  const baseUrl = 'https://github.com/cortexuvula/clip-ocr/releases/download/v0.9.0-rc.1';
  const betaManifest = {
    version: '0.9.0-rc.1',
    notes: 'Added: Beta channel support and table mode.',
    notes_url: 'https://github.com/cortexuvula/clip-ocr/releases/tag/v0.9.0-rc.1',
    pub_date: '2026-12-24T12:00:00.000Z',
    platforms: {
      'darwin-aarch64': { signature: fix.sigB64, url: `${baseUrl}/ClipOCR.app.tar.gz` },
      'darwin-x86_64': { signature: fix.sigB64, url: `${baseUrl}/ClipOCR.app.tar.gz` },
      'windows-x86_64': {
        signature: fix.sigB64,
        url: `${baseUrl}/ClipOCR_0.9.0-rc.1_x64-setup.exe`,
      },
      'windows-x86_64-nsis': {
        signature: fix.sigB64,
        url: `${baseUrl}/ClipOCR_0.9.0-rc.1_x64-setup.exe`,
      },
      'windows-x86_64-msi': {
        signature: fix.sigB64,
        url: `${baseUrl}/ClipOCR_0.9.0-rc.1_x64_en-US.msi`,
      },
      'linux-x86_64': {
        signature: fix.sigB64,
        url: `${baseUrl}/ClipOCR_0.9.0-rc.1_amd64.AppImage`,
      },
      'linux-x86_64-appimage': {
        signature: fix.sigB64,
        url: `${baseUrl}/ClipOCR_0.9.0-rc.1_amd64.AppImage`,
      },
    },
  };
  const manifestText = JSON.stringify(betaManifest, null, 2) + '\n';

  // Default (stable) mode must still reject prerelease versions
  assert.throws(
    () =>
      verifier.validateLatestJson({
        manifestText,
        expectedVersion: '0.9.0-rc.1',
        owner: 'cortexuvula',
        repo: 'clip-ocr',
      }),
    /not strict X\.Y\.Z/
  );

  // Beta mode validates prerelease manifests with full tag/URL/signature enforcement
  const ok = verifier.validateLatestJson({
    manifestText,
    expectedVersion: '0.9.0-rc.1',
    owner: 'cortexuvula',
    repo: 'clip-ocr',
    allowPrerelease: true,
  });
  assert.equal(ok.version, '0.9.0-rc.1');
  assert.equal(ok.platformCount, 7);
});

test('extractChangelogNotes parses Keep-a-Changelog sections and sanitizes plain text', () => {
  const fs = require('node:fs');
  const sample = [
    '# Changelog',
    '',
    '## [0.9.0-rc.1] - 2026-12-25',
    '',
    '### Added',
    '- **Code mode**: Disables `autocorrect` for [docs](https://example.com).',
    '- Beta channel support\x00with control char.',
    '',
    '## [0.8.0] - 2026-12-24',
    '',
    '### Fixed',
    '- Hardened updater.',
    '',
    '[0.9.0-rc.1]: https://github.com/cortexuvula/clip-ocr/compare/v0.8.0...v0.9.0-rc.1',
    '[0.8.0]: https://github.com/cortexuvula/clip-ocr/releases/tag/v0.8.0',
  ].join('\n');

  const rc = verifier.extractChangelogNotes(sample, 'v0.9.0-rc.1');
  assert.ok(rc);
  assert.match(rc.markdown, /\*\*Code mode\*\*/);
  assert.doesNotMatch(rc.markdown, /Hardened updater/);
  assert.equal(
    rc.plainText,
    'Added:\n- Code mode: Disables autocorrect for docs.\n- Beta channel supportwith control char.'
  );

  const v08 = verifier.extractChangelogNotes(sample, '0.8.0');
  assert.ok(v08);
  assert.equal(v08.plainText, 'Fixed:\n- Hardened updater.');
  assert.doesNotMatch(v08.markdown, /\[0\.8\.0\]:/);

  // Missing or malformed version returns null
  assert.equal(verifier.extractChangelogNotes(sample, '0.99.0'), null);
  assert.equal(verifier.extractChangelogNotes(sample, 'not-a-version'), null);

  // Truncates long notes cleanly to <= maxChars with ellipsis
  const longText = 'a'.repeat(1200);
  const sanitized = verifier.sanitizePlainNotes(longText, 100);
  assert.equal(Array.from(sanitized).length, 100);
  assert.ok(sanitized.endsWith('…'));

  // Real repository CHANGELOG.md parses cleanly for shipped releases
  const repoChangelog = fs.readFileSync(
    path.resolve(__dirname, '..', 'CHANGELOG.md'),
    'utf8'
  );
  const real08 = verifier.extractChangelogNotes(repoChangelog, '0.8.0');
  assert.ok(real08 && real08.plainText.length > 0 && real08.plainText.length <= 1000);
});
