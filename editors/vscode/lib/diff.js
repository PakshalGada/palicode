'use strict';

/**
 * Parse a unified diff into per-file old/new previews for vscode.diff.
 * The preview contains only hunk content (context + removed/added lines),
 * which is enough for inline review of the model's changes.
 */
function parseUnifiedDiff(text) {
  const files = [];
  const lines = String(text || '').split('\n');
  let current = null;
  let hunk = false;

  const startFile = (oldPath, newPath) => {
    const clean = (value) => String(value || '').replace(/^[ab]\//, '');
    const cleanOld = clean(oldPath);
    const cleanNew = clean(newPath);
    const deleted = cleanNew === '/dev/null';
    const created = cleanOld === '/dev/null';
    current = {
      path: created ? cleanNew : deleted ? cleanOld : cleanNew || cleanOld,
      oldPath: created ? '' : cleanOld,
      newPath: deleted ? '' : cleanNew,
      oldText: '',
      newText: '',
      hunks: 0,
    };
    files.push(current);
    hunk = false;
  };

  for (let index = 0; index < lines.length; index += 1) {
    const line = lines[index];
    if (line.startsWith('--- ')) {
      const next = lines[index + 1] || '';
      if (next.startsWith('+++ ')) {
        startFile(line.slice(4).trim(), next.slice(4).trim());
        index += 1;
      }
      continue;
    }
    if (!current) {
      continue;
    }
    if (line.startsWith('@@')) {
      current.hunks += 1;
      hunk = true;
      continue;
    }
    if (!hunk || line.startsWith('\\ No newline')) {
      continue;
    }
    if (line.startsWith('+')) {
      current.newText += `${line.slice(1)}\n`;
    } else if (line.startsWith('-')) {
      current.oldText += `${line.slice(1)}\n`;
    } else if (line.startsWith(' ')) {
      current.oldText += `${line.slice(1)}\n`;
      current.newText += `${line.slice(1)}\n`;
    }
  }

  return files.filter((file) => file.oldText || file.newText || file.hunks > 0);
}

module.exports = { parseUnifiedDiff };
