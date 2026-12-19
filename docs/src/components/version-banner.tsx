import Link from "next/link"
import type { Version } from "@/lib/versions"

type Props = {
  active: Version
  defaultVersion: string
}

/**
 * Banner shown above the page body whenever the user is viewing docs for a
 * non-current version (unreleased preview or legacy release). Hidden on the
 * current stable version.
 */
export function VersionBanner({ active, defaultVersion }: Props) {
  if (active.status === "current") return null

  const isUnreleased = active.status === "unreleased"
  const message = isUnreleased
    ? "You're reading the unreleased preview docs. APIs and pages may change before the next release."
    : "You're reading docs for a previous release."

  return (
    <div className="version-banner my-4 flex flex-col gap-1 rounded-md border px-4 py-3 text-sm sm:flex-row sm:items-center sm:justify-between">
      <span>
        <strong className="font-semibold">{active.label}</strong> — {message}
      </span>
      <Link
        href={`/${defaultVersion}`}
        className="font-medium underline underline-offset-2 hover:no-underline"
      >
        Switch to the current docs →
      </Link>
    </div>
  )
}
