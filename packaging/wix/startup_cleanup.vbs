Option Explicit

' Only remove this installation's exact per-user startup command. Never delete the Run key.
Sub RemoveStartupEntry()
    On Error Resume Next
    Dim shell, valuePath, existing, expected
    expected = Chr(34) & Session.Property("YTSAVE_STARTUP_EXE") & Chr(34) & " --windows-startup"
    If Len(Session.Property("YTSAVE_STARTUP_EXE")) = 0 Then Exit Sub
    valuePath = "HKCU\Software\Microsoft\Windows\CurrentVersion\Run\" & Session.Property("YTSAVE_STARTUP_NAME")
    Set shell = CreateObject("WScript.Shell")
    If Err.Number <> 0 Then Exit Sub
    Err.Clear
    existing = shell.RegRead(valuePath)
    If Err.Number <> 0 Then Exit Sub
    If VarType(existing) <> vbString Then Exit Sub
    If StrComp(existing, expected, vbTextCompare) = 0 Then
        Err.Clear
        shell.RegDelete valuePath
        If Err.Number <> 0 Then
            Session.Log "Could not remove matching Yt Save startup entry."
        End If
    End If
End Sub
