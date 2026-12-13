export function canManagePlayTogetherAccess(input: {
  mock: boolean;
  direct: boolean;
  sharing: boolean;
  codec: "h264" | "pyrowave";
}): boolean {
  return !input.mock && input.direct && input.sharing && input.codec === "h264";
}
