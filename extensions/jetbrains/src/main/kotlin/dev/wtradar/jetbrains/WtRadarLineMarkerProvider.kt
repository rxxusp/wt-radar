package dev.wtradar.jetbrains

import com.intellij.codeInsight.daemon.LineMarkerInfo
import com.intellij.codeInsight.daemon.LineMarkerProvider
import com.intellij.openapi.components.service
import com.intellij.openapi.editor.markup.GutterIconRenderer
import com.intellij.openapi.util.text.StringUtil
import com.intellij.psi.PsiDocumentManager
import com.intellij.psi.PsiElement
import com.intellij.psi.PsiWhiteSpace

/**
 * Displays inline gutter badges (`info`, `warn`, `block`) on colliding lines
 * with rich HTML tooltips describing tier, peer worktree, developer/agent,
 * line ranges, and critical asset rules.
 */
class WtRadarLineMarkerProvider : LineMarkerProvider {

    override fun getLineMarkerInfo(element: PsiElement): LineMarkerInfo<*>? {
        // Attach line markers only to leaf PSI elements per IntelliJ Platform guidelines.
        if (element.firstChild != null || element is PsiWhiteSpace) {
            return null
        }

        val psiFile = element.containingFile ?: return null
        val virtualFile = psiFile.virtualFile ?: return null
        val project = element.project
        if (project.isDisposed) {
            return null
        }

        val service = project.service<WtRadarProjectService>()
        val fileCollisions = service.collisionsForVirtualFile(virtualFile)
        if (fileCollisions.isEmpty()) {
            return null
        }

        val document = PsiDocumentManager.getInstance(project).getDocument(psiFile) ?: return null
        val startOffset = element.textRange?.startOffset ?: return null
        val lineZeroBased = document.getLineNumber(startOffset)
        val lineStartOffset = document.getLineStartOffset(lineZeroBased)

        // Emit at most one gutter icon per line: only on the first non-whitespace leaf on that line.
        val prefixText = document.charsSequence.subSequence(lineStartOffset, startOffset)
        if (prefixText.any { !it.isWhitespace() }) {
            return null
        }

        val lineOneBased = lineZeroBased + 1
        val matchingForLine = fileCollisions.filter { collision ->
            if (collision.overlappingRanges.isEmpty()) {
                lineZeroBased == 0
            } else {
                collision.overlappingRanges.any { range ->
                    val lo = minOf(range.startLine, range.endLine)
                    val hi = maxOf(range.startLine, range.endLine)
                    lineOneBased in lo..hi
                }
            }
        }

        if (matchingForLine.isEmpty()) {
            return null
        }

        val topSeverity = matchingForLine.maxBy { it.severity.rank }.severity
        val icon = WtRadarIcons.forSeverity(topSeverity)

        return LineMarkerInfo(
            element,
            element.textRange,
            icon,
            { buildTooltipHtml(matchingForLine) },
            null,
            GutterIconRenderer.Alignment.LEFT,
            { "wt-radar ${topSeverity.wireName} collision" },
        )
    }

    companion object {
        fun buildTooltipHtml(collisions: List<CollisionEvent>): String {
            val sb = StringBuilder("<html><body>")
            collisions.forEachIndexed { idx, c ->
                if (idx > 0) sb.append("<hr/>")
                val sev = StringUtil.escapeXmlEntities(c.severity.wireName.uppercase())
                val tier = StringUtil.escapeXmlEntities(c.tier.displayLabel())
                val summary = StringUtil.escapeXmlEntities(c.summary)
                val remoteWt = StringUtil.escapeXmlEntities(c.remoteWorktreeId)
                val peer = if (!c.remoteAgentId.isNullOrBlank()) {
                    "${StringUtil.escapeXmlEntities(c.remoteDeveloperId)} " +
                        "(agent: <code>${StringUtil.escapeXmlEntities(c.remoteAgentId)}</code>)"
                } else {
                    StringUtil.escapeXmlEntities(c.remoteDeveloperId)
                }
                val ranges = StringUtil.escapeXmlEntities(formatLineRanges(c.overlappingRanges))

                sb.append("<b>wt-radar · ").append(sev).append("</b> — ").append(tier).append("<br/>")
                sb.append(summary).append("<br/>")
                sb.append("Worktree: <code>").append(remoteWt).append("</code> · Peer: ").append(peer)
                sb.append(" · Lines: ").append(ranges)
                if (!c.ruleId.isNullOrBlank()) {
                    sb.append("<br/>Critical rule: <code>")
                        .append(StringUtil.escapeXmlEntities(c.ruleId))
                        .append("</code>")
                }
            }
            sb.append("</body></html>")
            return sb.toString()
        }
    }
}
