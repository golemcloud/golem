const { CONTEXT, DEPLOY_PRIME_URL } = process.env;
export const isPreview = Boolean(CONTEXT && CONTEXT !== "production");

export function publicOrigin(site: URL) {
  return isPreview && DEPLOY_PRIME_URL ? new URL(DEPLOY_PRIME_URL) : site;
}
