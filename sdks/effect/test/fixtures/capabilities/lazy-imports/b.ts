import { note } from "./shared.js"
note("b")
export const name = "b"
export const nested = () => import("./c.js")
