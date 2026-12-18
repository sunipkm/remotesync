import { describe, expect, it } from "vitest";
import { accessText, portsProblem } from "./access";

describe("a collaborator's access", () => {
  it("takes ports and ranges, TCP or UDP", () => {
    for (const ok of ["", "5432", "5432, 8000-8100", "udp/53, tcp/80", "1-65535"]) expect(portsProblem(ok)).toBeNull();
  });
  it("names what isn't a port", () => {
    for (const bad of ["any", "0", "65536", "90-80", "5432 80", "ssh"]) expect(portsProblem(bad)).toContain(bad);
  });
  it("reads as text", () => {
    expect(accessText({ account: 1, login: "a", ssh: true, ports: ["5432", "udp/53"] })).toBe("SSH, 5432, udp/53");
    expect(accessText({ account: 1, login: "a", ssh: false, ports: ["80"] })).toBe("80");
  });
});
