import { Head } from "nextra/components"
import "nextra-theme-docs/style-prefixed.css"
import "../styles/globals.css"
import { DevWarningFilter } from "@/components/dev-warning-filter"

export const metadata = {
  title: {
    template: "%s – Learn Golem",
    default: "Learn Golem",
  },
  description:
    "Build apps and AI agents with Golem. Set permissions, recover interrupted work and deploy locally, on your own servers or on Golem Cloud.",
}

export default async function RootLayout({ children }: { children: React.ReactNode }) {
  return (
    <html lang="en" dir="ltr" suppressHydrationWarning>
      <Head
        color={{
          hue: { dark: 22, light: 17 },
          saturation: { dark: 95, light: 87 },
          lightness: { dark: 75, light: 39 },
        }}
        backgroundColor={{ light: "#faf9f4", dark: "#201f1c" }}
      >
        <meta name="viewport" content="width=device-width, initial-scale=1.0" />
        <meta property="og:title" content="Learn Golem" />
        <meta
          property="og:description"
          content="Build apps and AI agents with Golem. Set permissions, recover interrupted work and deploy locally, on your own servers or on Golem Cloud."
        />
      </Head>
      <body className="font-sans">
        <DevWarningFilter />
        {children}
      </body>
    </html>
  )
}
