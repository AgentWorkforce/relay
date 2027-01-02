import type {
  ActionSchema,
  AgentRelayActionDescriptor,
  JsonSchemaLiteObject,
  JsonSchemaLiteType,
  ZodLikeSchema,
} from '@agent-relay/sdk/actions';
import { z } from 'zod';

/**
 * Adapters between the JSON-schema-lite action schema format used by the Agent
 * Relay actions registry and the zod schemas the MCP SDK expects for tool input
 * validation. Also handles serializing descriptors for the `list_actions` tool.
 */

export function isSchemaObject(schema: ActionSchema | undefined): schema is JsonSchemaLiteObject {
  return Boolean(
    schema &&
    typeof schema === 'object' &&
    !Array.isArray(schema) &&
    typeof (schema as { safeParse?: unknown }).safeParse !== 'function'
  );
}

function getSchemaDescription(schema: ActionSchema | undefined): string | undefined {
  return isSchemaObject(schema) && typeof schema.description === 'string' ? schema.description : undefined;
}

/** Convert a JSON-schema-lite node into an equivalent zod type. */
export function zodFromJsonSchema(schema: ActionSchema | undefined): z.ZodType {
  if (schema === false) {
    return z.never();
  }

  if (!isSchemaObject(schema)) {
    return z.unknown();
  }

  const types = Array.isArray(schema.type) ? schema.type : [schema.type];
  const options = types.map((schemaType) => zodFromJsonSchemaType(schema, schemaType));
  const zodType = options.length > 1 ? z.union(options) : (options[0] ?? z.unknown());

  const description = getSchemaDescription(schema);
  return description ? zodType.describe(description) : zodType;
}

function zodFromJsonSchemaType(
  schema: JsonSchemaLiteObject,
  schemaType: JsonSchemaLiteType | undefined
): z.ZodType {
  let zodType: z.ZodType;
  switch (schemaType) {
    case 'array':
      zodType = z.array(zodFromJsonSchema(schema.items));
      break;
    case 'boolean':
      zodType = z.boolean();
      break;
    case 'integer':
      // The registry checks Number.isInteger, whereas Zod's int() also imposes
      // safe-integer bounds. Keep the JSON Schema type for MCP tool discovery.
      zodType = z.number().refine(Number.isInteger).meta({ type: 'integer' });
      break;
    case 'null':
      zodType = z.null();
      break;
    case 'number':
      zodType = z.number();
      break;
    case 'object':
      if (schema.properties) {
        const required = new Set(schema.required ?? []);
        const shape: Record<string, z.ZodType> = {};
        for (const [key, childSchema] of Object.entries(schema.properties)) {
          const child = zodFromJsonSchema(childSchema);
          shape[key] = required.has(key) ? child : child.optional();
        }
        zodType = z.looseObject(shape);
      } else {
        zodType = z.record(z.string(), z.unknown());
      }
      break;
    case 'string':
      zodType = z.string();
      break;
    default:
      zodType = z.unknown();
      break;
  }

  return zodType;
}

function zodObjectShape(schema: ActionSchema | undefined): Record<string, z.ZodType> | undefined {
  if (schema instanceof z.ZodObject) {
    return schema.shape;
  }
  return undefined;
}

/** Build the MCP tool `inputSchema` (a zod shape) from an action input schema. */
export function actionToolInputSchema(schema: ActionSchema | undefined): Record<string, z.ZodType> {
  const zodShape = zodObjectShape(schema);
  if (zodShape) {
    return zodShape;
  }

  if (!isSchemaObject(schema) || schema.type !== 'object') {
    return {
      input: z.unknown().describe('Action input payload. The action registry performs final validation.'),
    };
  }

  const required = new Set(schema.required ?? []);
  const shape: Record<string, z.ZodType> = {};
  for (const [key, childSchema] of Object.entries(schema.properties ?? {})) {
    const child = zodFromJsonSchema(childSchema);
    shape[key] = required.has(key) ? child : child.optional();
  }
  return shape;
}

/** Whether an action accepts properties its input schema does not declare. */
function allowsUndeclaredProperties(schema: ActionSchema | undefined): boolean {
  if (schema instanceof z.ZodObject) {
    const { catchall } = schema.def;
    return catchall !== undefined && !(catchall instanceof z.ZodNever);
  }
  return isSchemaObject(schema) && schema.type === 'object' && schema.additionalProperties !== false;
}

/**
 * Build the MCP tool input object for an action. The MCP SDK turns a bare shape
 * into an object that drops undeclared properties before the tool runs, so an
 * action that allows other properties needs an object that keeps them. The
 * registry checks those properties, and runs the schema's own transforms once.
 */
export function actionToolInput(schema: ActionSchema | undefined): z.ZodObject {
  const shape = actionToolInputSchema(schema);
  return allowsUndeclaredProperties(schema) ? z.looseObject(shape) : z.object(shape);
}

/**
 * Normalize raw MCP tool args into the shape the action handler expects: object
 * schemas pass through, while scalar/opaque schemas unwrap the `{ input }` envelope.
 */
export function actionInvocationInput(descriptor: AgentRelayActionDescriptor, args: unknown): unknown {
  const schema = descriptor.inputSchema;
  if (zodObjectShape(schema)) {
    return args;
  }
  if (!isSchemaObject(schema) || schema.type !== 'object') {
    return typeof args === 'object' && args !== null && 'input' in args
      ? (args as { input?: unknown }).input
      : args;
  }
  return args;
}

function isZodLikeSchema(schema: ActionSchema | undefined): schema is ZodLikeSchema {
  return Boolean(
    schema &&
    typeof schema === 'object' &&
    !Array.isArray(schema) &&
    typeof (schema as { safeParse?: unknown }).safeParse === 'function'
  );
}

function serializableActionSchema(schema: ActionSchema): unknown {
  if (isSchemaObject(schema)) {
    return schema;
  }
  if (isZodLikeSchema(schema)) {
    return {
      type: 'zod',
      ...(schema.description ? { description: schema.description } : {}),
    };
  }
  return schema;
}

/** Project an action descriptor into a JSON-serializable form for `list_actions`. */
export function serializableActionDescriptor(
  descriptor: AgentRelayActionDescriptor
): Record<string, unknown> {
  return {
    name: descriptor.name,
    description: descriptor.description,
    visibility: descriptor.visibility,
    ...(descriptor.inputSchema ? { inputSchema: serializableActionSchema(descriptor.inputSchema) } : {}),
    ...(descriptor.outputSchema ? { outputSchema: serializableActionSchema(descriptor.outputSchema) } : {}),
  };
}
