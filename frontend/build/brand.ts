import brand from "../../config/brand.json" with { type: "json" };

/**
 * The service name shown to users, from config/brand.json. Rename the
 * service by editing that file only: the build passes it to the app as
 * `__APP_NAME__` and into index.html as `%APP_NAME%` (vite.config.ts).
 */
export function appName(config: { name?: unknown } = brand): string {
  const { name } = config;
  if (
    typeof name !== "string" ||
    !name.trim() ||
    name !== name.trim() ||
    // Plain text only: it lands in <title> and in document.title.
    /[\p{Cc}<>&]/u.test(name)
  ) {
    throw new Error(
      "config/brand.json: `name` must be a non-empty plain string",
    );
  }
  return name;
}
