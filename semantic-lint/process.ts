import { execFile } from "node:child_process"

export async function processOutput(
  executable: string,
  args: string[],
  options: { cwd?: string; signal?: AbortSignal; input?: string; scanner?: boolean } = {}
): Promise<Buffer> {
  options.signal?.throwIfAborted()
  return await new Promise((resolve, reject) => {
    const child = execFile(executable, args, {
      ...(options.cwd ? { cwd: options.cwd } : {}),
      ...(options.signal ? { signal: options.signal } : {}),
      encoding: "buffer",
      maxBuffer: 64 * 1024 * 1024,
      windowsHide: true
    }, (error, stdout, stderr) => {
      if (error && !(options.scanner && error.code === 1 && stdout[0] === 91)) {
        reject(
          new Error(
            `${executable} failed: ${
              [stderr, stdout].map((bytes) => bytes.toString("utf8").trim()).filter(Boolean).join("\n") || error.message
            }`,
            { cause: error }
          )
        )
      } else resolve(stdout)
    })
    child.stdin?.on("error", (error: NodeJS.ErrnoException) => {
      if (error.code !== "EPIPE") reject(error)
    })
    child.stdin?.end(options.input ?? "")
  })
}
