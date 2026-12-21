import { Head } from "nextra/components"
import "nextra-theme-docs/style-prefixed.css"
import "../styles/globals.css"
import { DevWarningFilter } from "@/components/dev-warning-filter"

export const metadata = {
  title: {
    template: "%s – Golem Cloud",
    default: "Golem Cloud",
  },
  description: "Learn how to build, deploy, and manage applications on Golem Cloud.",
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
        <meta property="og:title" content="Golem Cloud" />
        <meta
          property="og:description"
          content="Learn how to build, deploy, and manage applications on Golem Cloud."
        />
      </Head>
      <body className="font-sans">
        <DevWarningFilter />
        {children}
      </body>
    </html>
  )
}
