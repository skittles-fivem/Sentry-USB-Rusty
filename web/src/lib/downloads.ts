/** Where the Pi keeps a file or folder the web server shows under /TeslaCam. */
export function piPath(path: string): string {
  return path.startsWith("/TeslaCam/") ? `/mutable${path}` : path
}

/** Downloads one file as it is, not packed in a zip. */
export function downloadFile(path: string) {
  const link = document.createElement("a")
  link.href = `/api/files/download?path=${encodeURIComponent(piPath(path))}`
  link.download = path.split("/").pop() ?? ""
  document.body.appendChild(link)
  link.click()
  link.remove()
}

/** Downloads several files or folders as one zip. The Pi refuses the whole zip when one path is missing. */
export function downloadZip(paths: string[]) {
  const form = document.createElement("form")
  form.method = "POST"
  form.action = "/api/files/download-zip-multi"
  form.style.display = "none"
  const input = document.createElement("input")
  input.type = "hidden"
  input.name = "paths"
  input.value = JSON.stringify(paths.map(piPath))
  form.appendChild(input)
  document.body.appendChild(form)
  form.submit()
  form.remove()
}
