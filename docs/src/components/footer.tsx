import {
  DiscordLogoIcon,
  EnvelopeClosedIcon,
  GitHubLogoIcon,
  TwitterLogoIcon,
} from "@radix-ui/react-icons"
import { websiteOrigin } from "@/lib/site"
import { GolemLogo } from "./golem-logo"

export function Footer() {
  const year = new Date().getFullYear()
  return (
    <footer className="learn-footer mt-auto print:hidden">
      <a href={websiteOrigin} aria-label="Golem home">
        <GolemLogo />
      </a>
      <span>© {year} Golem Cloud, Inc.</span>
      <nav aria-label="Golem">
        {[...golem, ...support].map(item => (
          <a key={item.href} href={item.href}>
            {item.name} ↗
          </a>
        ))}
      </nav>
      <nav aria-label="Community">
        {socials.map(item => (
          <a key={item.href} href={item.href} aria-label={item.name}>
            <item.icon className="h-5 w-5" aria-hidden="true" />
          </a>
        ))}
      </nav>
    </footer>
  )
}

const support = [
  { name: "Blog", href: `${websiteOrigin}/blog/` },
  { name: "Help Center", href: "https://help.golem.cloud" },
]

const golem = [{ name: "About", href: `${websiteOrigin}/about/` }]

const socials = [
  {
    name: "Github",
    href: "https://github.com/golemcloud",
    icon: GitHubLogoIcon,
  },
  {
    name: "Twitter",
    href: "https://twitter.com/golemcloud",
    icon: TwitterLogoIcon,
  },
  {
    name: "Email",
    href: "mailto:contact@golem.cloud",
    icon: EnvelopeClosedIcon,
  },
  {
    name: "Discord",
    href: "https://discord.gg/UjXeH8uG4x",
    icon: DiscordLogoIcon,
  },
] as const
