// fleet-design/no-inline-style-design: a JSX `style` never sets a color,
// a background, a border, a shadow, spacing, size or type. Those belong to
// the stylesheet and its tokens (docs/design/lint.md). A `style` may set a
// custom property (`"--label": color`, how data colors reach a role), a
// transform, or a position computed at run time (`top`, `left`).

/** A style property name in kebab case (Solid takes both `fontSize` and `font-size`). */
function kebab(name) {
  return name.replace(/[A-Z]/g, (letter) => `-${letter.toLowerCase()}`).toLowerCase();
}

/** Design properties: color, fill, border, outline, shadow, spacing, size and type. Positions (`top`, `inset`) and transforms are not. */
const DESIGN_PROPERTY =
  /^(?:color|caret-color|accent-color|fill|stroke|text-decoration-color|text-emphasis-color|column-rule(?:-\w+)?|background(?:-color|-image)?|border(?:-[\w-]+)?|outline(?:-[\w-]+)?|box-shadow|text-shadow|margin(?:-[\w-]+)?|padding(?:-[\w-]+)?|gap|row-gap|column-gap|(?:min-|max-)?(?:width|height|inline-size|block-size)|font(?:-size|-weight|-family|-style)?|line-height|letter-spacing|z-index)$/;

/** The object literals a style expression can evaluate to: through `?:`, `&&`, `||`, `??` and parentheses. */
function findVariable(scope, name) {
  for (let current = scope; current; current = current.upper) {
    const variable = current.set.get(name);
    if (variable) return variable;
  }
  return undefined;
}

function styleObjects(expression, getScope, out = [], seen = new Set()) {
  if (seen.has(expression)) return out;
  seen.add(expression);
  if (expression === null || expression === undefined) return out;
  switch (expression.type) {
    case "ObjectExpression":
      out.push(expression);
      // `{ ...base, ...(on && { color }) }`: what a spread brings in is checked too.
      for (const property of expression.properties) if (property.type === "SpreadElement") styleObjects(property.argument, getScope, out, seen);
      break;
    case "Identifier": {
      // `style={styles}`: a const bound to an object literal. The name is
      // resolved in its own scope, so a const's initializer is read where
      // it was written, never through a same-named local at the JSX site.
      const definition = findVariable(getScope(expression), expression.name)?.defs.at(-1);
      // Only `const name = {…}`: a destructuring pattern binds part of its initializer, not all of it.
      if (definition?.type === "Variable" && definition.parent.kind === "const" && definition.node.id.type === "Identifier") {
        styleObjects(definition.node.init, getScope, out, seen);
      }
      break;
    }
    case "ConditionalExpression":
      styleObjects(expression.consequent, getScope, out, seen);
      styleObjects(expression.alternate, getScope, out, seen);
      break;
    case "LogicalExpression":
      styleObjects(expression.left, getScope, out, seen);
      styleObjects(expression.right, getScope, out, seen);
      break;
    case "SequenceExpression":
      styleObjects(expression.expressions.at(-1), getScope, out, seen);
      break;
    case "TSAsExpression":
    case "TSSatisfiesExpression":
    case "TSNonNullExpression":
      styleObjects(expression.expression, getScope, out, seen);
      break;
    default:
      break;
  }
  return out;
}

function keyName(property) {
  if (property.type !== "Property" || property.computed) return null;
  if (property.key.type === "Identifier") return property.key.name;
  if (property.key.type === "Literal" && typeof property.key.value === "string") return property.key.value;
  return null;
}

const noInlineStyleDesign = {
  meta: {
    type: "problem",
    docs: { description: "Disallow colors, spacing, size and type in a JSX style attribute; use classes and tokens." },
    schema: [],
    messages: {
      property: "`style` sets `{{name}}`: put it in the stylesheet with a token (docs/design/lint.md).",
      string: "A string `style` is blocked by the CSP and bypasses the tokens: use a class.",
    },
  },
  create(context) {
    return {
      JSXAttribute(node) {
        if (node.name.type !== "JSXIdentifier" || node.name.name !== "style" || node.value === null) return;
        if (node.value.type === "Literal") {
          context.report({ node, messageId: "string" });
          return;
        }
        const expression = node.value.type === "JSXExpressionContainer" ? node.value.expression : null;
        for (const object of styleObjects(expression, (at) => context.sourceCode.getScope(at))) {
          for (const property of object.properties) {
            const name = keyName(property);
            if (name !== null && !name.startsWith("--") && DESIGN_PROPERTY.test(kebab(name))) {
              context.report({ node: property, messageId: "property", data: { name } });
            }
          }
        }
      },
    };
  },
};

export default {
  meta: { name: "eslint-plugin-fleet-design" },
  rules: { "no-inline-style-design": noInlineStyleDesign },
};
