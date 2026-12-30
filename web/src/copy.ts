/** Copies the text of a field and returns what to tell the user. */
export async function copy(field: HTMLInputElement | HTMLTextAreaElement): Promise<string> {
  try {
    // The clipboard API is missing on plain http. The old command still works there.
    if (navigator.clipboard) await navigator.clipboard.writeText(field.value)
    else {
      field.select()
      if (!document.execCommand('copy')) throw new Error()
    }
    return 'Copied.'
  } catch {
    field.select()
    return 'Press Ctrl+C or Cmd+C to copy.'
  }
}

/**
 * Copies a secret that is fetched on the click, so it never stands in the page. Throws what the fetch throws.
 * Safari copies only during the click: the clipboard takes the promise and waits for the value.
 */
export async function copySecret(get: () => Promise<string>): Promise<string> {
  // The old command needs the text in a field, which a secret must not be.
  if (!navigator.clipboard) return 'The browser copies a password only over https.'
  const value = get()
  try {
    if (typeof ClipboardItem === 'undefined') await navigator.clipboard.writeText(await value)
    else await navigator.clipboard.write([new ClipboardItem({ 'text/plain': value.then((v) => new Blob([v], { type: 'text/plain' })) })])
    return 'Copied.'
  } catch {
    await value // its own error says more than the refusal
    return 'The browser refused to copy.'
  }
}

/** Gives a text to the browser as a file. */
export function download(name: string, text: string, type: string) {
  const url = URL.createObjectURL(new Blob([text], { type }))
  Object.assign(document.createElement('a'), { href: url, download: name }).click()
  // Some browsers read the address only after click() returns.
  setTimeout(() => URL.revokeObjectURL(url), 1000)
}
