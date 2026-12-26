import path from "node:path";
import { fileURLToPath } from "node:url";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

const transport = new StdioClientTransport({
  command: process.execPath,
  args: [path.join(root, "dist/index.js")],
  stderr: "inherit",
});

const client = new Client({ name: "searxng-smoke-test", version: "0.0.0" });

try {
  await client.connect(transport);
  const tools = await client.listTools();
  console.log("TOOLS:", tools.tools.map((tool) => tool.name).join(", "));

  const result = await client.callTool({
    name: "search",
    arguments: { query: "linux containers", limit: 3 },
  });
  console.log("SEARCH isError:", result.isError === true);
  console.log(result.content?.[0]?.text?.slice(0, 2000) ?? "(no text content)");

  const status = await client.callTool({ name: "instances", arguments: { probe: true } });
  console.log("INSTANCES isError:", status.isError === true);
  console.log(status.content?.[0]?.text?.slice(0, 1500) ?? "(no text content)");
} finally {
  await client.close();
}
