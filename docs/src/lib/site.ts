// Use the same PR for download commands and links between Learn and the website.
const pr = process.env.GOLEM_PREVIEW_PR

export const learnOrigin = pr
  ? `https://golem-learn-pr-${pr}.vercel.app`
  : "https://learn.golem.cloud"
export const websiteOrigin = pr
  ? `https://deploy-preview-${pr}--golemcloud.netlify.app`
  : "https://golem.cloud"
