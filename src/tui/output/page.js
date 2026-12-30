(() => {
  const output = document.getElementById('output');
  const tags = new Set(['h1', 'h2', 'h3', 'h4', 'h5', 'h6', 'p', 'blockquote', 'pre', 'code', 'ul', 'ol', 'li', 'em', 'strong']);
  const source = new EventSource('./events');
  let generation = 0;
  let revision = 0;
  source.onmessage = (event) => {
    const update = JSON.parse(event.data);
    if (update.generation < generation || update.revision <= revision) return;
    generation = update.generation;
    revision = update.revision;
    const fragment = document.createDocumentFragment();
    const stack = [fragment];
    for (const token of update.content) {
      const parent = stack.at(-1);
      if (tags.has(token.open)) {
        const node = document.createElement(token.open);
        parent.append(node);
        stack.push(node);
      } else if (token === 'close' && stack.length > 1) {
        stack.pop();
      } else if (typeof token.text === 'string') {
        parent.append(document.createTextNode(token.text));
      } else if (typeof token.code === 'string') {
        const code = document.createElement('code');
        code.textContent = token.code;
        parent.append(code);
      } else if (token === 'break' || token === 'rule') {
        parent.append(document.createElement(token === 'break' ? 'br' : 'hr'));
      }
    }
    if (update.folded > 0) {
      const note = document.createElement('p');
      note.textContent = `${update.folded} more line(s) in the terminal`;
      fragment.append(note);
    } else if (!fragment.hasChildNodes()) {
      fragment.append('No visible completed response.');
    }
    output.replaceChildren(fragment);
  };
  source.onerror = () => {
    source.close();
    output.textContent = 'Output connection closed. Responses remain in the terminal.';
  };
})();
