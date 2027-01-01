import { describe, expect, it } from 'vitest';
import { z } from 'zod';

import { actionToolInputSchema } from './action-schema.js';

describe('actionToolInputSchema', () => {
  it('accepts every type listed in a type array', () => {
    const input = z.object(
      actionToolInputSchema({
        type: 'object',
        properties: {
          note: { type: ['string', 'null'] },
          limit: { type: ['integer', 'string'] },
        },
        required: ['note'],
      })
    );

    expect(input.safeParse({ note: 'hi' }).success).toBe(true);
    expect(input.safeParse({ note: null }).success).toBe(true);
    expect(input.safeParse({ note: null, limit: 5 }).success).toBe(true);
    expect(input.safeParse({ note: null, limit: 'all' }).success).toBe(true);
    expect(input.safeParse({ note: 3 }).success).toBe(false);
    expect(input.safeParse({ note: null, limit: 1.5 }).success).toBe(false);
  });

  it('matches the registry integer range in nullable unions', () => {
    const input = z.object(
      actionToolInputSchema({
        type: 'object',
        properties: { count: { type: ['null', 'integer'] } },
        required: ['count'],
      })
    );

    expect(input.safeParse({ count: null }).success).toBe(true);
    expect(input.safeParse({ count: 2 ** 53 }).success).toBe(true);
    expect(input.safeParse({ count: 1.5 }).success).toBe(false);
    expect(z.toJSONSchema(input).properties?.count).toMatchObject({
      type: ['null', 'integer'],
    });
  });
});
