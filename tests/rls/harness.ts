/**
 * The gqlize RLS reference harness: runs one fixture through the real gqlize
 * (commit pinned in regen.sh) and prints the golden result as JSON.
 *
 * A fixture (plain JSON, read by this harness and by tests/rls.rs alike):
 *
 *   {
 *     "adapter":     { "bypassRole"?, "softDeleteFlag"?, "schema"? },
 *     "manageRoles": bool,
 *     "definitions": [ gqlize Definition (Sequelize DataTypes names), with options.rls ],
 *     "compile":     { "rules", "dbRolePrefix", "settings", "settingTypes"? }   compileRlsPolicies
 *     "apply":       true → every model in the compiled result gets
 *                    options.rls = { enabled: true, policies: { ...declared, ...compiled } }
 *     "expressions": [ { "name", "model", "expr" } ]          compilePolicyExpression
 *     "settings":    [ { "name", "type" } ]                   rls.setting()
 *     "runtime":     [ { "name", "settings", "role"?, "softDelete"? } ]
 *     "config":      [ { "bypassRole"?, "softDeleteFlag"? } ]       adapter validation
 *   }
 *
 * Errors are recorded as `{ "error": message }` where they happen.
 */
import { readFileSync } from "node:fs";
import Sequelize from "sequelize";
import { Ormize } from "@azerothian/ormize";
import { rls } from "@azerothian/ormize/rls";
import { compileRlsPolicies } from "@azerothian/utilize/permissions";
import SequelizeAdapter from "@azerothian/ormize-adapter-sequelize";
import {
  buildCompilerHost, compileModelPolicies, extractRlsModels, generateRlsSql,
} from "/src/packages/ormize-adapter-sequelize/src/rls/sync-row-security";
import { compilePolicyExpression } from "/src/packages/ormize-adapter-sequelize/src/rls/compile-policy";

type Json = any;

function dataType(t: Json): Json {
  const dt: Json = (Sequelize as Json).DataTypes;
  if (typeof t === "string") {
    return dt[t];
  }
  const [name, ...args] = t;
  return dt[name](...args);
}

function definition(def: Json): Json {
  const define: Json = {};
  for (const [field, spec] of Object.entries<Json>(def.define || {})) {
    define[field] = { ...spec, type: dataType(spec.type) };
  }
  return { ...def, define };
}

function attempt<T>(f: () => T): T | { error: string } {
  try {
    return f();
  } catch (e) {
    return { error: (e as Error).message };
  }
}

async function main() {
  const fixture = JSON.parse(readFileSync(process.argv[2], "utf8"));
  const out: Json = {};
  const defs: Json[] = fixture.definitions || [];

  if (fixture.compile) {
    const c = fixture.compile;
    out.compiled = attempt(() => compileRlsPolicies(c.rules, {
      dbRole: (role: string) => `${c.dbRolePrefix ?? ""}${role}`,
      settings: c.settings,
      settingTypes: c.settingTypes,
    }));
    if (fixture.apply && !out.compiled.error) {
      for (const def of defs) {
        const compiled = out.compiled[def.name];
        if (!compiled) continue;
        def.options = def.options || {};
        const declared = def.options.rls || {};
        def.options.rls = { ...declared, enabled: true, policies: { ...(declared.policies || {}), ...compiled } };
      }
    }
  }

  const adapterCfg = fixture.adapter || {};
  const ctxSettings = (ctx: Json) => ctx.settings ?? fixture.emptyContextSettings ?? {};
  const adapter: Json = new SequelizeAdapter({
    rls: {
      settings: ctxSettings,
      role: (ctx: Json) => ctx.role,
      ...(adapterCfg.bypassRole ? { bypassRole: adapterCfg.bypassRole } : {}),
      ...(adapterCfg.softDeleteFlag ? { softDeleteFlag: adapterCfg.softDeleteFlag } : {}),
    },
  }, { dialect: "postgres", logging: false, ...(adapterCfg.schema ? { schema: adapterCfg.schema } : {}) } as Json);
  const orm: Json = new Ormize({});
  orm.registerAdapter(adapter, "pg");
  const byName: Json = {};
  for (const def of defs) {
    await orm.addDefinition(definition(def));
    byName[def.name] = def;
  }
  await orm.initialise();

  const hostOptions = { functionOwner: adapterCfg.bypassRole, schema: adapterCfg.schema };
  if (defs.length > 0) {
    // Per-model compiled policies, from one host (hop functions accumulate).
    out.policies = attempt(() => {
      const host = buildCompilerHost(adapter.sequelize, byName, hostOptions);
      const result: Json = {};
      for (const m of extractRlsModels(host)) {
        if (!m.rls.enabled) continue;
        result[m.defName] = compileModelPolicies(host, m.defName, m.tableName, m.rls);
      }
      result.__hopFunctions = Array.from(host.hopFunctions.values()).map((f) => ({
        name: f.name, qualified: f.qualified, body: f.body, returnType: f.returnType,
      }));
      return result;
    });
    out.sql = attempt(() => {
      const host = buildCompilerHost(adapter.sequelize, byName, hostOptions);
      return generateRlsSql(host, extractRlsModels(host), { manageRoles: !!fixture.manageRoles });
    });
  }

  if (fixture.expressions) {
    out.expressions = fixture.expressions.map((e: Json) => ({
      name: e.name,
      ...(() => {
        const r = attempt(() => compilePolicyExpression(buildCompilerHost(adapter.sequelize, byName, hostOptions), e.model, e.expr));
        return typeof r === "string" ? { sql: r } : r;
      })(),
    }));
  }

  if (fixture.settings) {
    out.settings = fixture.settings.map((s: Json) => ({ name: s.name, type: s.type, result: attempt(() => rls.setting(s.name, s.type)) }));
  }

  if (fixture.runtime) {
    out.runtime = [];
    const log: Json[] = [];
    adapter.sequelize.query = async(sql: string, opts: Json) => {
      log.push(opts?.bind ? { sql, bind: opts.bind } : { sql });
      return [[], 0];
    };
    for (const r of fixture.runtime) {
      log.length = 0;
      const fake: Json = { commit: async() => undefined, rollback: async() => undefined };
      adapter.sequelize.transaction = async() => fake;
      const entry: Json = { name: r.name };
      try {
        const t = await adapter.beginTransaction({ settings: r.settings, role: r.role });
        entry.begin = [...log];
        if (r.softDelete) {
          log.length = 0;
          await adapter.sequelize.runHooks("beforeBulkDestroy", { model: { options: { paranoid: true } }, transaction: fake });
          await adapter.sequelize.runHooks("beforeBulkDestroy", { model: { options: { paranoid: true } }, transaction: fake });
          entry.softDelete = [...log];
        }
        log.length = 0;
        await t.commit();
        entry.reset = [...log];
      } catch (e) {
        entry.error = (e as Error).message;
      }
      out.runtime.push(entry);
    }
  }

  if (fixture.config) {
    out.config = fixture.config.map((c: Json) => {
      try {
        new SequelizeAdapter({ rls: { settings: () => ({}), role: () => undefined, ...c } }, { dialect: "postgres", logging: false } as Json);
        return { ok: true };
      } catch (e) {
        return { error: (e as Error).message };
      }
    });
  }

  process.stdout.write(JSON.stringify(out, null, 2) + "\n");
}

main().catch((e) => {
  process.stderr.write(String(e?.stack || e) + "\n");
  process.exit(1);
});
