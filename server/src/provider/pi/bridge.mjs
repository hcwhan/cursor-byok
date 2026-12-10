import { readFileSync } from "node:fs";

const object = value => value !== null && typeof value === "object" && !Array.isArray(value);

export default function (pi) {
  const { BYOK_PI_TOOLS_FILE, BYOK_PI_BRIDGE_URL, BYOK_PI_BRIDGE_TOKEN } = process.env;
  for (const tool of JSON.parse(readFileSync(BYOK_PI_TOOLS_FILE, "utf8"))) {
    const schema = object(tool.parameters) && Object.keys(tool.parameters).length
      ? tool.parameters : { additionalProperties: true };
    pi.registerTool({
      name: tool.name, label: tool.name, description: tool.description || tool.name,
      parameters: { ...schema, type: "object", properties: object(schema.properties) ? schema.properties : {} },
      executionMode: "parallel",
      async execute(toolCallId, params, signal) {
        try {
          const response = await fetch(BYOK_PI_BRIDGE_URL, {
            method: "POST", headers: { Authorization: "Bearer " + BYOK_PI_BRIDGE_TOKEN, "Content-Type": "application/json" },
            body: JSON.stringify({ toolCallId, name: tool.name, arguments: params ?? {} }), signal,
          });
          if (!response.ok) throw new Error("BYOK tool bridge: HTTP " + response.status);
          const data = await response.json();
          return { content: Array.isArray(data.content) ? data.content : [{ type: "text", text: String(data.text ?? "") }], details: {}, isError: Boolean(data.isError) };
        } catch (err) {
          return { content: [{ type: "text", text: String(err) }], details: {}, isError: true };
        }
      },
    });
  }
}
