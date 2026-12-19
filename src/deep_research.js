// The built-in deep-research workflow (PR12): breadth-first parallel
// investigation, then a synthesis pass. Deterministic per the workflow
// contract - agents do the exploring, the script only shapes the work.
export const meta = {"name":"deep-research","description":"Parallel multi-angle research with a synthesis pass"}

phase("Investigate");
const topic = args.topic || "the task at hand";
const angles = [
    "the problem's core mechanics and prior art",
    "the failure modes, edge cases, and risks",
    "the concrete implementation or solution paths",
];
const findings = await pipeline(angles, async (angle) => {
    const r = await agent(`Research ${angle} for: ${topic}. Be concrete, cite specifics.`, {
        label: `research: ${angle}`,
    });
    return { angle, findings: r };
});

phase("Synthesize");
const synthesis = await agent(
    `Synthesize these research findings about ${topic} into one coherent report:\n` +
    findings.map((f) => `## ${f.angle}\n${f.findings}`).join("\n\n"),
    { label: "synthesis" }
);
return synthesis;
