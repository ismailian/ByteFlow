import { test } from "node:test";
import assert from "node:assert/strict";
import { advance, buildQuery, folderId, objectKey, wanted } from "../src/filters.js";

test("filters", () => {
  const cfg = { namePrefix: "scan_", extensions: ".PDF, jpg" };
  assert.ok(wanted(cfg, "scan_1.pdf", "application/pdf"));
  assert.ok(wanted(cfg, "scan_2.JPG", "image/jpeg"));
  assert.ok(!wanted(cfg, "other.pdf", "application/pdf"));
  assert.ok(!wanted(cfg, "scan_3.png", "image/png"));
  assert.ok(!wanted({}, "scan_doc", "application/vnd.google-apps.document"));
  assert.ok(wanted({}, "anything", "text/plain"));
});

test("folder ids", () => {
  assert.equal(folderId(""), null);
  assert.equal(folderId("abc_D-1"), "abc_D-1");
  assert.equal(folderId("https://drive.google.com/drive/folders/1AbC?usp=sharing"), "1AbC");
  assert.throws(() => folderId("x' or '1'='1"));
});

test("query", () => {
  assert.equal(
    buildQuery({ source: "trash", folder: "F1" }, "2026-01-01T00:00:00.000Z"),
    "mimeType != 'application/vnd.google-apps.folder' and trashed = true and 'F1' in parents and modifiedTime >= '2026-01-01T00:00:00.000Z'",
  );
  assert.ok(!buildQuery({ source: "both" }, null).includes("trashed"));
});

test("keys and cursor", () => {
  assert.equal(objectKey("/gdrive/", "a/b.txt"), "gdrive/a_b.txt");
  assert.equal(objectKey("", "x"), "x");
  const s = { cursor: null, seen: {} };
  advance(s, { id: "a", modifiedTime: "1" });
  advance(s, { id: "b", modifiedTime: "1" });
  advance(s, { id: "c", modifiedTime: "2" });
  assert.deepEqual(s, { cursor: "2", seen: { c: "2" } });
});
