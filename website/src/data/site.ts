// Global site-wide constants and external URLs.
// Keep this file small — section-specific copy lives in `homepage.ts`.

export const site = {
  title: "Golem — A secure, reliable cloud for apps and AI agents",
  description:
    "Run apps written by you or your AI. Golem resumes interrupted work after a crash and enforces the permissions you set, even for code you’ve never read.",
  brand: {
    name: "Golem Cloud",
  },
} as const;

const docs = "https://learn.golem.cloud";
export const learn = `${docs}/v1.6`;

export const urls = {
  skill: "/skills/deploy-to-golem-cloud/SKILL.md",
  github: "https://github.com/golemcloud/golem",
  discord: "https://discord.com/invite/UjXeH8uG4x",
  quickstart: `${learn}/quickstart`,
  tracker: `${learn}/spending-tracker`,
  docs,
  releases: "https://github.com/golemcloud/golem/releases",
} as const;
