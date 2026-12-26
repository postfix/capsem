// Generated from Capsem OpenAPI. Do not edit.

import {z} from "zod";
import type {HostMount} from "../models/HostMount.js";

export const HostMountSchema: z.ZodType<HostMount> = z.strictObject({
  "read_only": z.boolean().exactOptional(),
  "source": z.string(),
  "target": z.string(),
});
