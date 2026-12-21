import Image from "next/image"

export function GolemLogo() {
  return (
    <Image
      className="golem-logo"
      src="/golem-horizontal-black.svg"
      alt="Golem"
      width={124}
      height={39}
      unoptimized
    />
  )
}

export function GolemIcon() {
  return (
    <Image
      className="golem-logo golem-icon"
      src="/golem-horizontal-black.svg"
      alt=""
      width={20}
      height={20}
      unoptimized
    />
  )
}
