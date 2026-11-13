'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { parseUnifiedDiff } = require('../lib/diff');

test('parses one file into old and new previews', () => {
  const diff = [
    '--- a/src/app.js',
    '+++ b/src/app.js',
    '@@ -1,3 +1,3 @@',
    ' const a = 1;',
    '-const b = 2;',
    '+const b = 3;',
    ' export { a, b };',
    '',
  ].join('\n');
  const [file] = parseUnifiedDiff(diff);
  assert.equal(file.path, 'src/app.js');
  assert.equal(file.hunks, 1);
  assert.match(file.oldText, /const b = 2/);
  assert.match(file.newText, /const b = 3/);
  assert.doesNotMatch(file.oldText, /const b = 3/);
  assert.doesNotMatch(file.newText, /const b = 2/);
  assert.match(file.oldText, /const a = 1/);
  assert.match(file.newText, /export \{ a, b \}/);
});

test('parses multiple files and new files', () => {
  const diff = [
    '--- /dev/null',
    '+++ b/src/new.js',
    '@@ -0,0 +1,2 @@',
    '+export const one = 1;',
    '+export const two = 2;',
    '--- a/old.js',
    '+++ /dev/null',
    '@@ -1 +0,0 @@',
    '-export const gone = true;',
  ].join('\n');
  const files = parseUnifiedDiff(diff);
  assert.equal(files.length, 2);
  assert.equal(files[0].path, 'src/new.js');
  assert.equal(files[0].oldText, '');
  assert.match(files[0].newText, /export const one/);
  assert.equal(files[1].path, 'old.js');
  assert.match(files[1].oldText, /gone/);
  assert.equal(files[1].newText, '');
});
