import { createServer } from "node:http"
import { readFileSync } from "node:fs"

createServer((request, response) => {
  console.log(request.method, request.url)
  response.end("ready")
}).listen(8181, "127.0.0.1")

createServer((request, response) => {
  const rate = readFileSync("rate.txt", "utf8").trim()
  console.log(request.method, request.url, rate)
  response.end(rate)
}).listen(8182, "127.0.0.1")
