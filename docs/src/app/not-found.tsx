import Link from "next/link"
import { GolemLogo } from "@/components/golem-logo"
import { DEFAULT_VERSION } from "@/lib/versions"

export default function NotFound() {
  return (
    <main className="learn-missing">
      <Link href={`/${DEFAULT_VERSION}`}>
        <GolemLogo />
      </Link>
      <p className="learn-label">Learn / 404</p>
      <h1>Page not found.</h1>
      <p>Check the address or look for this topic in the current documentation.</p>
      <Link href={`/${DEFAULT_VERSION}`}>Browse Learn →</Link>
    </main>
  )
}
