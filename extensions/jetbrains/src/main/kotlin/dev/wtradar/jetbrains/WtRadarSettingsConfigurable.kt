package dev.wtradar.jetbrains

import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.components.PersistentStateComponent
import com.intellij.openapi.components.Service
import com.intellij.openapi.components.State
import com.intellij.openapi.components.Storage
import com.intellij.openapi.components.service
import com.intellij.openapi.options.SearchableConfigurable
import com.intellij.openapi.project.ProjectManager
import com.intellij.openapi.ui.ComboBox
import com.intellij.ui.components.JBCheckBox
import com.intellij.ui.components.JBLabel
import com.intellij.ui.components.JBTextField
import com.intellij.util.ui.FormBuilder
import javax.swing.JComponent
import javax.swing.JPanel

@Service(Service.Level.APP)
@State(
    name = "WtRadarSettingsState",
    storages = [Storage("wtRadar.xml")],
)
class WtRadarSettingsState : PersistentStateComponent<WtRadarSettingsState.State> {

    data class State(
        var socketPath: String = "",
        var minSeverity: String = "info",
        var autoReconnect: Boolean = true,
    )

    private var state = State()

    override fun getState(): State = state

    override fun loadState(state: State) {
        this.state = state
    }

    val minimumSeverity: Severity
        get() = Severity.fromWire(state.minSeverity)

    companion object {
        fun getInstance(): WtRadarSettingsState =
            ApplicationManager.getApplication().getService(WtRadarSettingsState::class.java)
    }
}

/**
 * Application settings page under Settings -> Tools -> wt-radar.
 */
class WtRadarSettingsConfigurable : SearchableConfigurable {

    private var panel: JPanel? = null
    private var socketPathField: JBTextField? = null
    private var minSeverityCombo: ComboBox<String>? = null
    private var autoReconnectCheckBox: JBCheckBox? = null

    override fun getId(): String = "dev.wtradar.jetbrains.settings"

    override fun getDisplayName(): String = "wt-radar"

    override fun createComponent(): JComponent {
        val socketField = JBTextField().apply {
            emptyText.text = resolveSocketPath()
        }
        val severityBox = ComboBox(arrayOf("info", "warn", "block"))
        val reconnectBox = JBCheckBox("Automatically reconnect to local daemon with exponential backoff")

        socketPathField = socketField
        minSeverityCombo = severityBox
        autoReconnectCheckBox = reconnectBox

        reset()

        panel = FormBuilder.createFormBuilder()
            .addLabeledComponent(JBLabel("Daemon socket / pipe path override:"), socketField, 1, false)
            .addTooltip("Leave empty to use WT_RADAR_SOCKET or the platform default socket path.")
            .addLabeledComponent(JBLabel("Minimum collision severity:"), severityBox, 1, false)
            .addComponent(reconnectBox, 1)
            .addComponentFillVertically(JPanel(), 0)
            .panel

        return panel!!
    }

    override fun isModified(): Boolean {
        val current = WtRadarSettingsState.getInstance().state
        val uiSocket = socketPathField?.text?.trim().orEmpty()
        val uiSeverity = (minSeverityCombo?.selectedItem as? String) ?: "info"
        val uiReconnect = autoReconnectCheckBox?.isSelected ?: true

        return uiSocket != current.socketPath ||
            uiSeverity != current.minSeverity ||
            uiReconnect != current.autoReconnect
    }

    override fun apply() {
        val settings = WtRadarSettingsState.getInstance()
        settings.state.socketPath = socketPathField?.text?.trim().orEmpty()
        settings.state.minSeverity = (minSeverityCombo?.selectedItem as? String) ?: "info"
        settings.state.autoReconnect = autoReconnectCheckBox?.isSelected ?: true

        for (project in ProjectManager.getInstance().openProjects) {
            if (!project.isDisposed) {
                project.service<WtRadarProjectService>().applySettings()
            }
        }
    }

    override fun reset() {
        val current = WtRadarSettingsState.getInstance().state
        socketPathField?.text = current.socketPath
        minSeverityCombo?.selectedItem = current.minSeverity
        autoReconnectCheckBox?.isSelected = current.autoReconnect
    }

    override fun disposeUIResources() {
        panel = null
        socketPathField = null
        minSeverityCombo = null
        autoReconnectCheckBox = null
    }
}
