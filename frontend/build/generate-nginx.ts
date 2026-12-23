import { writeFileSync } from "node:fs";
import { nginxHeaders } from "./headers.ts";

const { map, snippet } = nginxHeaders();
writeFileSync("hsts.conf", map);
writeFileSync("security-headers.conf", snippet);
