// Global site-wide constants and external URLs.
// Keep this file small — section-specific copy lives in `homepage.ts`.

export const site = {
  title: "Golem — A cloud for every app, whoever wrote it",
  description:
    "Run apps and agents written by you or your AI. Golem resumes your code after a crash and enforces the limits you set.",
  brand: {
    name: "Golem",
  },
} as const;

export const urls = {
  github: "https://github.com/golemcloud/golem",
  discord: "https://discord.com/invite/UjXeH8uG4x",
  quickstart: "https://learn.golem.cloud/quickstart",
  docs: "https://learn.golem.cloud",
  releases: "https://github.com/golemcloud/golem/releases",
} as const;
